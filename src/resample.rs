//! Stateful mono resampling to the ASR rate, adapted from Hex's StreamingResampler.

use rubato::audioadapter_buffers::direct::InterleavedSlice;
use rubato::{Fft, FixedSync, Indexing, Resampler, WindowFunction};

pub const TARGET_SAMPLE_RATE: u32 = 16_000;
const CHUNK_SIZE: usize = 1024;

pub struct StreamingResampler {
    source_rate: u32,
    resampler: Option<Fft<f32>>,
    input: Vec<f32>,
    source_samples: usize,
    delay_remaining: usize,
    produced: usize,
}

impl StreamingResampler {
    pub fn new(source_rate: u32) -> Result<Self, String> {
        if !(8_000..=192_000).contains(&source_rate) {
            return Err(format!("unsupported source sample rate: {source_rate}"));
        }
        let resampler = (source_rate != TARGET_SAMPLE_RATE)
            .then(|| {
                Fft::new_custom(
                    source_rate as usize,
                    TARGET_SAMPLE_RATE as usize,
                    CHUNK_SIZE,
                    1,
                    1,
                    WindowFunction::BlackmanHarris2,
                    FixedSync::Input,
                )
                .map_err(|error| error.to_string())
            })
            .transpose()?;
        let delay_remaining = resampler.as_ref().map_or(0, Fft::output_delay);
        Ok(Self {
            source_rate,
            resampler,
            input: Vec::with_capacity(CHUNK_SIZE),
            source_samples: 0,
            delay_remaining,
            produced: 0,
        })
    }

    pub fn push(&mut self, mut samples: &[f32]) -> Result<Vec<f32>, String> {
        if samples.iter().any(|sample| !sample.is_finite()) {
            return Err("audio contains a non-finite sample".into());
        }
        self.source_samples = self.source_samples.saturating_add(samples.len());
        let Some(resampler) = &mut self.resampler else {
            self.produced = self.produced.saturating_add(samples.len());
            return Ok(samples.to_vec());
        };
        let mut output = Vec::new();
        while !samples.is_empty() {
            let take = samples.len().min(CHUNK_SIZE - self.input.len());
            self.input.extend_from_slice(&samples[..take]);
            samples = &samples[take..];
            if self.input.len() == CHUNK_SIZE {
                output.extend(resample_chunk(resampler, &self.input, false)?);
                self.input.clear();
            }
        }
        Ok(self.trim_delay(output))
    }

    pub fn finish(mut self) -> Result<Vec<f32>, String> {
        let expected =
            self.source_samples * TARGET_SAMPLE_RATE as usize / self.source_rate as usize;
        let Some(mut resampler) = self.resampler.take() else {
            return Ok(Vec::new());
        };
        let mut output = Vec::new();
        if !self.input.is_empty() {
            let flushed = resample_chunk(&mut resampler, &self.input, true)?;
            output.extend(self.trim_delay(flushed));
        }
        for _ in 0..8 {
            if self.produced >= expected {
                break;
            }
            let flushed = resample_chunk(&mut resampler, &[], true)?;
            output.extend(self.trim_delay(flushed));
        }
        let excess = self.produced.saturating_sub(expected);
        output.truncate(output.len().saturating_sub(excess));
        Ok(output)
    }

    fn trim_delay(&mut self, mut output: Vec<f32>) -> Vec<f32> {
        let trimmed = self.delay_remaining.min(output.len());
        output.drain(..trimmed);
        self.delay_remaining -= trimmed;
        self.produced = self.produced.saturating_add(output.len());
        output
    }
}

pub fn resample(samples: &[f32], source_rate: u32) -> Result<Vec<f32>, String> {
    let mut stream = StreamingResampler::new(source_rate)?;
    let mut output = stream.push(samples)?;
    output.extend(stream.finish()?);
    Ok(output)
}

fn resample_chunk(
    resampler: &mut Fft<f32>,
    samples: &[f32],
    partial: bool,
) -> Result<Vec<f32>, String> {
    let input = InterleavedSlice::new(samples, 1, samples.len())
        .map_err(|error| format!("invalid mono resampling input: {error}"))?;
    let indexing = partial.then(|| Indexing {
        partial_len: Some(samples.len()),
        ..Indexing::default()
    });
    resampler
        .process(&input, indexing.as_ref())
        .map(|output| output.take_data())
        .map_err(|error| format!("resampling failed: {error}"))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    fn sine(rate: u32, seconds: usize) -> Vec<f32> {
        (0..rate as usize * seconds)
            .map(|index| (index as f32 * 440.0 * std::f32::consts::TAU / rate as f32).sin() * 0.5)
            .collect()
    }

    #[test]
    fn odd_sized_chunks_match_the_one_shot_reference() {
        let source = sine(48_000, 2);
        let expected = resample(&source, 48_000).unwrap();
        let mut stream = StreamingResampler::new(48_000).unwrap();
        let mut actual = Vec::new();
        for chunk in source.chunks(137) {
            actual.extend(stream.push(chunk).unwrap());
        }
        actual.extend(stream.finish().unwrap());
        assert_eq!(actual.len(), expected.len());
        let error = actual
            .iter()
            .zip(&expected)
            .map(|(left, right)| (left - right).abs())
            .fold(0_f32, f32::max);
        assert!(error < 1.0e-6, "chunk boundary error {error}");
    }

    #[test]
    fn native_rate_is_lossless_and_invalid_rates_are_rejected() {
        let source = sine(16_000, 1);
        assert_eq!(resample(&source, 16_000).unwrap(), source);
        assert!(StreamingResampler::new(0).is_err());
    }

    #[test]
    fn non_finite_audio_is_rejected_without_advancing_the_stream() {
        let mut stream = StreamingResampler::new(48_000).unwrap();
        assert!(stream.push(&[f32::NAN]).is_err());
        assert_eq!(stream.source_samples, 0);
    }
}
