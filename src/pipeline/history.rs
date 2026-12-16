//! Bounded shared PCM history aligning delayed Sortformer timestamps with
//! earlier mixed-audio samples. Audio is never split into per-speaker tracks.

use std::collections::VecDeque;

use crate::domain::TimeSpan;
use crate::ports::{PCM_SAMPLE_RATE_HZ, PortError};

pub const SAMPLES_PER_MS: u64 = (PCM_SAMPLE_RATE_HZ as u64) / 1_000;
const SAMPLES_PER_MS_USIZE: usize = (PCM_SAMPLE_RATE_HZ as usize) / 1_000;

/// Fixed-capacity ring buffer over the most recent mono 16 kHz samples.
#[derive(Debug)]
pub struct PcmHistory {
    capacity_samples: usize,
    oldest_sample: u64,
    pushed_samples: u64,
    samples: VecDeque<f32>,
}

impl PcmHistory {
    pub fn new(history_ms: u32) -> Result<Self, PortError> {
        let capacity = u64::from(history_ms)
            .checked_mul(SAMPLES_PER_MS)
            .and_then(|count| usize::try_from(count).ok())
            .filter(|&count| count > 0)
            .ok_or_else(|| {
                PortError::InvalidConfiguration("PCM history capacity overflow".to_owned())
            })?;
        Ok(Self {
            capacity_samples: capacity,
            oldest_sample: 0,
            pushed_samples: 0,
            samples: VecDeque::with_capacity(capacity.min(PCM_SAMPLE_RATE_HZ as usize * 5)),
        })
    }

    #[cfg(test)]
    pub fn capacity_samples(&self) -> usize {
        self.capacity_samples
    }

    #[cfg(test)]
    pub fn oldest_sample(&self) -> u64 {
        self.oldest_sample
    }

    #[cfg(test)]
    pub fn pushed_samples(&self) -> u64 {
        self.pushed_samples
    }

    pub fn current_end_ms(&self) -> u64 {
        (self.pushed_samples / SAMPLES_PER_MS).saturating_add(u64::from(
            !self.pushed_samples.is_multiple_of(SAMPLES_PER_MS),
        ))
    }

    /// Append mono 16 kHz samples, evicting the oldest samples beyond capacity.
    pub fn push(&mut self, chunk: &[f32]) -> Result<(), PortError> {
        if chunk.iter().any(|sample| !sample.is_finite()) {
            return Err(PortError::InvalidConfiguration(
                "PCM history received non-finite samples".to_owned(),
            ));
        }
        let count = u64::try_from(chunk.len())
            .map_err(|_| PortError::InvalidConfiguration("PCM chunk length overflow".to_owned()))?;
        self.pushed_samples = self.pushed_samples.checked_add(count).ok_or_else(|| {
            PortError::InvalidConfiguration("PCM sample clock overflow".to_owned())
        })?;

        if chunk.len() >= self.capacity_samples {
            let skip = chunk.len() - self.capacity_samples;
            self.oldest_sample = self.pushed_samples - self.capacity_samples as u64;
            self.samples.clear();
            self.samples.extend(chunk[skip..].iter().copied());
            return Ok(());
        }

        let total = self.samples.len().saturating_add(chunk.len());
        let evict = total.saturating_sub(self.capacity_samples);
        for _ in 0..evict {
            self.samples.pop_front();
        }
        self.oldest_sample = self.oldest_sample.saturating_add(evict as u64);
        self.samples.extend(chunk.iter().copied());
        Ok(())
    }

    /// Slice exact `[start_ms, end_ms)` audio from the shared mixed stream.
    /// Returns an explicit error when the span was already evicted by the
    /// bounded history rather than transcribing the wrong audio.
    pub fn slice(&self, span: TimeSpan) -> Result<Vec<f32>, PortError> {
        if span.end_ms < span.start_ms {
            return Err(PortError::InvalidConfiguration(
                "utterance span end precedes start".to_owned(),
            ));
        }
        let start = span.start_ms.saturating_mul(SAMPLES_PER_MS);
        let end = span
            .end_ms
            .saturating_mul(SAMPLES_PER_MS)
            .min(self.pushed_samples);
        if end <= start {
            return Err(PortError::InvalidConfiguration(format!(
                "utterance span {}..{} ms contains no pushed audio",
                span.start_ms, span.end_ms
            )));
        }
        if start < self.oldest_sample {
            return Err(PortError::Unavailable(format!(
                "utterance audio at {} ms was evicted from the {} ms PCM history (backpressure)",
                span.start_ms,
                self.capacity_samples / SAMPLES_PER_MS_USIZE
            )));
        }
        let skip = usize::try_from(start - self.oldest_sample)
            .map_err(|_| PortError::Backend("PCM history index overflow".to_owned()))?;
        let take = usize::try_from(end - start)
            .map_err(|_| PortError::Backend("PCM history length overflow".to_owned()))?;
        let slice: Vec<f32> = self.samples.iter().skip(skip).take(take).copied().collect();
        if slice.len() != take {
            return Err(PortError::Backend(
                "PCM history slice fell outside the retained buffer".to_owned(),
            ));
        }
        Ok(slice)
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::cast_precision_loss, clippy::float_cmp)]

    use super::*;

    #[test]
    fn ring_buffer_evicts_oldest_samples_and_slices_exact_spans() {
        let mut history = PcmHistory::new(1_000).unwrap();
        assert_eq!(history.capacity_samples(), 16_000);
        let first: Vec<f32> = (0..10_000).map(|i| i as f32).collect();
        history.push(&first).unwrap();
        assert_eq!(history.oldest_sample(), 0);
        assert_eq!(history.current_end_ms(), 625);
        assert_eq!(
            history
                .slice(TimeSpan::new(100, 200).unwrap())
                .unwrap()
                .len(),
            1_600
        );

        let second = vec![1.0_f32; 10_000];
        history.push(&second).unwrap();
        assert_eq!(history.oldest_sample(), 4_000);
        assert_eq!(history.pushed_samples(), 20_000);
        assert!(history.slice(TimeSpan::new(100, 200).unwrap()).is_err());
        let tail = history.slice(TimeSpan::new(900, 1_250).unwrap()).unwrap();
        assert_eq!(tail.len(), 5_600);
        assert!(tail.iter().all(|&value| value == 1.0));

        history.push(&vec![2.0_f32; 20_000]).unwrap();
        assert_eq!(history.oldest_sample(), 24_000);
        assert_eq!(
            history.slice(TimeSpan::new(1_500, 2_500).unwrap()).unwrap(),
            vec![2.0; 16_000]
        );
    }
}
