//! Estimate shared access congestion independently of the selected ICE pair.
use std::collections::VecDeque;

const RECENT: usize = 10;
const HISTORY: usize = 60;
pub const RECOVERY_REPLIES: usize = 3;
const JITTER_MS: u32 = 15;

#[derive(Default)]
pub struct ProbeWindow {
    history: VecDeque<Option<u32>>,
    recent: usize,
    degraded: bool,
    before_degradation: Option<u32>,
}

pub struct Reading {
    pub rtt_ms: Option<u32>,
    pub rtt_increase_ms: u32,
    pub loss: f64,
    pub recovered: bool,
}

impl ProbeWindow {
    pub fn push(&mut self, rtt: Option<u32>) -> Reading {
        if self.history.len() == HISTORY {
            self.history.pop_front();
        }
        self.history.push_back(rtt);
        self.recent = (self.recent + 1).min(RECENT);

        // Use the prior median, not the absolute RTT to a different destination.
        let typical = self
            .before_degradation
            .or_else(|| median(self.history.iter().rev().skip(RECENT).filter_map(|&v| v), 5));
        let mut tail: Vec<_> = self
            .history
            .iter()
            .rev()
            .take(RECOVERY_REPLIES)
            .filter_map(|&v| v)
            .collect();
        tail.sort_unstable();
        let healthy_tail = tail.len() == RECOVERY_REPLIES
            && tail[2] - tail[0] <= JITTER_MS
            && typical.is_none_or(|normal| tail[2] <= normal.saturating_add(JITTER_MS));
        let recovered = self.degraded && healthy_tail;
        if recovered {
            self.degraded = false;
            self.before_degradation = None;
            self.recent = RECOVERY_REPLIES;
        }

        let current: Vec<_> = self
            .history
            .iter()
            .rev()
            .take(self.recent)
            .filter_map(|&v| v)
            .collect();
        let missing = self.recent - current.len();
        let rtt_ms = median(current.iter().copied(), 1).filter(|_| !tail.is_empty());
        let reading = Reading {
            rtt_ms,
            recovered,
            rtt_increase_ms: match (rtt_ms, typical) {
                (Some(now), Some(normal)) if current.len() >= 5 => now.saturating_sub(normal),
                _ => 0,
            },
            // No replies may mean ICMP is blocked, not that media is losing.
            // One missed probe alone is not a loss signal either.
            loss: if self.recent == RECENT && current.len() >= 4 && missing >= 2 {
                missing as f64 / RECENT as f64
            } else {
                0.0
            },
        };
        if !self.degraded
            && (reading.rtt_increase_ms >= 2 * JITTER_MS
                || reading.loss > 0.0
                || (typical.is_some() && tail.is_empty()))
        {
            self.degraded = true;
            self.before_degradation = typical;
        }
        reading
    }
}

fn median(samples: impl Iterator<Item = u32>, minimum: usize) -> Option<u32> {
    let mut samples: Vec<_> = samples.collect();
    if samples.len() < minimum {
        return None;
    }
    samples.sort_unstable();
    Some(samples[samples.len() / 2])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probe_debounces_spikes_and_retries_once_after_recovery() {
        let mut window = ProbeWindow::default();
        for _ in 0..25 {
            window.push(Some(23));
        }
        assert_eq!(window.push(Some(145)).rtt_ms, Some(23));
        assert_eq!(window.push(None).loss, 0.0);
        for _ in 0..10 {
            window.push(Some(90));
        }
        for _ in 0..65 {
            let reading = window.push(Some(90));
            assert!(!reading.recovered);
            assert!(reading.rtt_increase_ms >= 60);
        }
        assert!(!window.push(Some(23)).recovered);
        assert!(!window.push(Some(25)).recovered);
        let reading = window.push(Some(24));
        assert!(reading.recovered);
        assert_eq!(reading.rtt_ms, Some(24));
        assert_eq!(reading.rtt_increase_ms, 0);
        assert!(!window.push(Some(24)).recovered);
    }

    #[test]
    fn icmp_loss_needs_replies_and_never_treats_blocked_icmp_as_media_loss() {
        let mut window = ProbeWindow::default();
        for sample in [
            None,
            Some(20),
            None,
            Some(20),
            Some(20),
            Some(20),
            Some(20),
            Some(20),
            Some(20),
            Some(20),
        ] {
            window.push(sample);
        }
        let reading = window.push(None);
        assert_eq!(reading.loss, 0.2);
        assert!(!window.push(Some(20)).recovered);
        assert!(!window.push(Some(20)).recovered);
        assert!(window.push(Some(20)).recovered);

        let mut silent = ProbeWindow::default();
        for _ in 0..90 {
            let reading = silent.push(None);
            assert_eq!(reading.rtt_ms, None);
            assert_eq!(reading.loss, 0.0);
            assert!(!reading.recovered);
        }
    }
}
