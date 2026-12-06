//! Bounded audio admission. Capture must report saturation, never grow without limit.

use std::collections::VecDeque;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PushError {
    Full { accepted: usize, attempted: usize },
    NonFiniteSample,
}

#[derive(Debug)]
pub struct AudioBuffer {
    samples: VecDeque<f32>,
    capacity: usize,
}

impl AudioBuffer {
    pub fn new(capacity: usize) -> Self {
        Self {
            samples: VecDeque::with_capacity(capacity.min(16_384)),
            capacity,
        }
    }

    pub fn push(&mut self, samples: &[f32]) -> Result<(), PushError> {
        if samples.iter().any(|sample| !sample.is_finite()) {
            return Err(PushError::NonFiniteSample);
        }
        let accepted = self.capacity.saturating_sub(self.samples.len());
        if samples.len() > accepted {
            return Err(PushError::Full {
                accepted,
                attempted: samples.len(),
            });
        }
        self.samples.extend(samples.iter().copied());
        Ok(())
    }

    pub fn pop_chunk(&mut self, maximum: usize) -> Vec<f32> {
        let count = maximum.min(self.samples.len());
        self.samples.drain(..count).collect()
    }

    pub fn len(&self) -> usize {
        self.samples.len()
    }

    pub fn is_empty(&self) -> bool {
        self.samples.is_empty()
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn saturation_rejects_the_whole_new_chunk_without_changing_old_audio() {
        let mut buffer = AudioBuffer::new(4);
        buffer.push(&[0.1, 0.2, 0.3]).unwrap();
        assert_eq!(
            buffer.push(&[0.4, 0.5]),
            Err(PushError::Full {
                accepted: 1,
                attempted: 2
            })
        );
        assert_eq!(buffer.pop_chunk(4), vec![0.1, 0.2, 0.3]);
    }

    #[test]
    fn non_finite_samples_are_not_admitted() {
        let mut buffer = AudioBuffer::new(2);
        assert_eq!(buffer.push(&[f32::NAN]), Err(PushError::NonFiniteSample));
        assert!(buffer.is_empty());
    }
}
