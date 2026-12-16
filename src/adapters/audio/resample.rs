//! Stateful 16 kHz mono normalization.
//!
//! `StreamingResampler` adapts the proven `hex-vrc/src/resample.rs` FFT
//! resampler (`rubato::Fft`, Blackman-Harris 2 window, fixed input sync).
//! `PcmNormalizer` feeds native-rate capture chunks through it while keeping
//! the exact 16 kHz output sample cursor aligned with the capture timeline:
//! when a chunk is dropped or a device reports a discontinuity, the resampler
//! state is reset so pre-gap and post-gap audio never bleed into each other,
//! and the output cursor advances by the missing duration so `PcmFrame::start_ms`
//! never compresses lost time.

use std::collections::VecDeque;

use rubato::Resampler;
use rubato::audioadapter_buffers::direct::InterleavedSlice;
use rubato::{Fft, FixedSync, Indexing, WindowFunction};

use crate::ports::{PCM_SAMPLE_RATE_HZ, PcmFrame, PortError};

use super::chunk::AudioChunk;

pub const TARGET_SAMPLE_RATE: u32 = PCM_SAMPLE_RATE_HZ;
/// Mirrors `ports::audio::MAX_FRAME_SAMPLES` (one second of 16 kHz mono PCM).
pub const MAX_FRAME_SAMPLES: usize = PCM_SAMPLE_RATE_HZ as usize;
/// FFT input block size in source frames (1024 frames ≈ 21 ms at 48 kHz).
pub const RESAMPLER_CHUNK_SIZE: usize = 1024;
const MAX_FLUSH_CHUNKS: usize = 64;

/// Convert a source-rate sample count to a 16 kHz sample count (rounded to
/// nearest) without intermediate `u64` overflow.
pub fn scale_samples(count: u64, from_rate: u32, to_rate: u32) -> u64 {
    let numerator = u128::from(count) * u128::from(to_rate) + u128::from(from_rate / 2);
    u64::try_from(numerator / u128::from(from_rate)).unwrap_or(u64::MAX)
}

/// Exact 16 kHz timeline position in milliseconds for a sample index.
pub fn sample_index_to_ms(sample_index: u64) -> u64 {
    u64::try_from(u128::from(sample_index) * 1_000 / u128::from(TARGET_SAMPLE_RATE))
        .unwrap_or(u64::MAX)
}

#[derive(Debug)]
pub struct StreamingResampler {
    source_rate: u32,
    resampler: Option<Fft<f32>>,
    input: Vec<f32>,
    source_samples: usize,
    delay_remaining: usize,
    produced: usize,
}

impl StreamingResampler {
    pub fn new(source_rate: u32) -> Result<Self, PortError> {
        if !(8_000..=192_000).contains(&source_rate) {
            return Err(PortError::InvalidConfiguration(format!(
                "unsupported source sample rate: {source_rate} Hz"
            )));
        }
        let resampler = (source_rate != TARGET_SAMPLE_RATE)
            .then(|| {
                Fft::new_custom(
                    source_rate as usize,
                    TARGET_SAMPLE_RATE as usize,
                    RESAMPLER_CHUNK_SIZE,
                    1,
                    1,
                    WindowFunction::BlackmanHarris2,
                    FixedSync::Input,
                )
                .map_err(|error| {
                    PortError::Backend(format!("could not create FFT resampler: {error}"))
                })
            })
            .transpose()?;
        let delay_remaining = resampler.as_ref().map_or(0, Resampler::output_delay);
        Ok(Self {
            source_rate,
            resampler,
            input: Vec::with_capacity(RESAMPLER_CHUNK_SIZE),
            source_samples: 0,
            delay_remaining,
            produced: 0,
        })
    }

    pub fn source_rate(&self) -> u32 {
        self.source_rate
    }

    pub fn push(&mut self, mut samples: &[f32]) -> Result<Vec<f32>, PortError> {
        if samples.iter().any(|sample| !sample.is_finite()) {
            return Err(PortError::InvalidConfiguration(
                "audio contains a non-finite sample".to_owned(),
            ));
        }
        self.source_samples = self.source_samples.saturating_add(samples.len());
        let Some(resampler) = &mut self.resampler else {
            self.produced = self.produced.saturating_add(samples.len());
            return Ok(samples.to_vec());
        };
        let mut output = Vec::new();
        while !samples.is_empty() {
            let take = samples.len().min(RESAMPLER_CHUNK_SIZE - self.input.len());
            self.input.extend_from_slice(&samples[..take]);
            samples = &samples[take..];
            if self.input.len() == RESAMPLER_CHUNK_SIZE {
                output.extend(resample_chunk(resampler, &self.input, false)?);
                self.input.clear();
            }
        }
        Ok(self.trim_delay(output))
    }

    /// Flush the remaining partial input and resampler tail, returning exactly
    /// `floor(source_samples * 16000 / source_rate) - produced` tail samples.
    pub fn finish(mut self) -> Result<Vec<f32>, PortError> {
        let expected = (u128::from(self.source_samples as u64) * 16_000
            / u128::from(self.source_rate)) as usize;
        let Some(mut resampler) = self.resampler.take() else {
            return Ok(Vec::new());
        };
        let mut output = Vec::new();
        if !self.input.is_empty() {
            let flushed = resample_chunk(&mut resampler, &self.input, true)?;
            output.extend(self.trim_delay(flushed));
        }
        for _ in 0..MAX_FLUSH_CHUNKS {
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

pub fn resample(samples: &[f32], source_rate: u32) -> Result<Vec<f32>, PortError> {
    let mut stream = StreamingResampler::new(source_rate)?;
    let mut output = stream.push(samples)?;
    output.extend(stream.finish()?);
    Ok(output)
}

fn resample_chunk(
    resampler: &mut Fft<f32>,
    samples: &[f32],
    partial: bool,
) -> Result<Vec<f32>, PortError> {
    let input = InterleavedSlice::new(samples, 1, samples.len())
        .map_err(|error| PortError::Backend(format!("invalid mono resampling input: {error}")))?;
    let indexing = partial.then(|| Indexing {
        partial_len: Some(samples.len()),
        ..Indexing::default()
    });
    resampler
        .process(&input, indexing.as_ref())
        .map(rubato::audioadapter_buffers::owned::InterleavedOwned::take_data)
        .map_err(|error| PortError::Backend(format!("resampling failed: {error}")))
}

/// Maximum queued discontinuity markers when a consumer pushes several chunks
/// before popping frames. Excess markers coalesce by keeping the latest jump.
const MAX_PENDING_GAPS: usize = 1_024;

/// Stateful normalizer from native-rate `AudioChunk`s to bounded 16 kHz mono
/// `PcmFrame`s with exact timeline `start_ms`.
///
/// Tracks both the produced timeline cursor and the emitted cursor. If a
/// discontinuity arrives while pre-gap samples are still buffered, a gap
/// marker records the resume position so `pop_frame` splits at the boundary
/// and resumes at the exact post-gap timestamp without synthesizing silence.
#[derive(Debug)]
pub struct PcmNormalizer {
    resampler: Option<StreamingResampler>,
    source_cursor: u64,
    timeline_cursor: u64,
    emitted_cursor: u64,
    pending: VecDeque<f32>,
    pending_gaps: VecDeque<(usize, u64)>,
    finished: bool,
}

impl Default for PcmNormalizer {
    fn default() -> Self {
        Self::new()
    }
}

impl PcmNormalizer {
    pub fn new() -> Self {
        Self {
            resampler: None,
            source_cursor: 0,
            timeline_cursor: 0,
            emitted_cursor: 0,
            pending: VecDeque::new(),
            pending_gaps: VecDeque::new(),
            finished: false,
        }
    }

    pub fn source_cursor(&self) -> u64 {
        self.source_cursor
    }

    /// Timeline position immediately after the last produced or dropped sample.
    pub fn output_cursor(&self) -> u64 {
        self.timeline_cursor
            .max(self.emitted_cursor + self.pending.len() as u64)
    }

    pub fn has_pending(&self) -> bool {
        !self.pending.is_empty()
    }

    fn record_gap(&mut self, resume_cursor: u64) {
        if self.pending.is_empty() && self.pending_gaps.is_empty() {
            self.emitted_cursor = resume_cursor;
        } else if self.pending_gaps.len() >= MAX_PENDING_GAPS {
            if let Some(last) = self.pending_gaps.back_mut() {
                last.1 = resume_cursor;
            }
        } else {
            self.pending_gaps
                .push_back((self.pending.len(), resume_cursor));
        }
        self.timeline_cursor = resume_cursor;
    }

    pub fn push_chunk(&mut self, chunk: &AudioChunk) -> Result<(), PortError> {
        if self.finished {
            return Err(PortError::InvalidConfiguration(
                "audio normalizer was already flushed".to_owned(),
            ));
        }
        if chunk.samples.is_empty() {
            return Ok(());
        }
        if chunk.samples.iter().any(|sample| !sample.is_finite()) {
            return Err(PortError::InvalidConfiguration(
                "audio contains a non-finite sample".to_owned(),
            ));
        }
        if self.resampler.is_none() {
            self.resampler = Some(StreamingResampler::new(chunk.sample_rate)?);
            self.source_cursor = chunk.first_sample;
            self.timeline_cursor =
                scale_samples(chunk.first_sample, chunk.sample_rate, TARGET_SAMPLE_RATE);
            if self.pending.is_empty() && self.pending_gaps.is_empty() {
                self.emitted_cursor = self.timeline_cursor;
            }
        }
        let current_rate = self
            .resampler
            .as_ref()
            .map_or(chunk.sample_rate, StreamingResampler::source_rate);
        let rate_changed = current_rate != chunk.sample_rate;
        let needs_reset =
            rate_changed || chunk.discontinuity || chunk.first_sample != self.source_cursor;
        if needs_reset {
            // Flush the pre-gap resampler completely (partial FFT input plus
            // its in-flight filter delay) so pre-gap audio keeps its exact
            // sample count before the timeline jumps across the gap.
            if let Some(previous) = self.resampler.take() {
                let tail = previous.finish()?;
                self.timeline_cursor = self.timeline_cursor.saturating_add(tail.len() as u64);
                self.pending.extend(tail);
            }
            let gap_source = chunk.first_sample.saturating_sub(self.source_cursor);
            let gap_output = scale_samples(gap_source, current_rate, TARGET_SAMPLE_RATE);
            let resume_cursor = self.output_cursor().saturating_add(gap_output);
            self.record_gap(resume_cursor);
            self.resampler = Some(StreamingResampler::new(chunk.sample_rate)?);
        }
        let Some(resampler) = self.resampler.as_mut() else {
            return Err(PortError::Backend(
                "audio normalizer failed to initialize its resampler".to_owned(),
            ));
        };
        self.source_cursor = chunk.first_sample;
        let normalized = resampler.push(&chunk.samples)?;
        self.source_cursor = self
            .source_cursor
            .saturating_add(chunk.samples.len() as u64);
        self.timeline_cursor = self.timeline_cursor.saturating_add(normalized.len() as u64);
        self.pending.extend(normalized);
        Ok(())
    }

    /// Flush the trailing FFT/filter tail into the pending queue.
    pub fn finish(&mut self) -> Result<(), PortError> {
        if self.finished {
            return Ok(());
        }
        self.finished = true;
        if let Some(resampler) = self.resampler.take() {
            let tail = resampler.finish()?;
            self.timeline_cursor = self.timeline_cursor.saturating_add(tail.len() as u64);
            self.pending.extend(tail);
        }
        Ok(())
    }

    /// Pop up to `max_samples` (clamped to `1..=MAX_FRAME_SAMPLES`) of 16 kHz
    /// mono PCM with the exact timeline `start_ms` and caller's `stream_id`.
    pub fn pop_frame(
        &mut self,
        stream_id: crate::domain::StreamId,
        max_samples: usize,
    ) -> Option<PcmFrame> {
        while let Some((0, resume_cursor)) = self.pending_gaps.front().copied() {
            self.pending_gaps.pop_front();
            self.emitted_cursor = resume_cursor;
        }
        if self.pending.is_empty() {
            return None;
        }
        let mut count = max_samples
            .clamp(1, MAX_FRAME_SAMPLES)
            .min(self.pending.len());
        if let Some((gap_offset, _)) = self.pending_gaps.front() {
            count = count.min(*gap_offset);
        }
        let samples: Vec<f32> = self.pending.drain(..count).collect();
        let start_ms = sample_index_to_ms(self.emitted_cursor);
        self.emitted_cursor = self.emitted_cursor.saturating_add(count as u64);
        for (offset, _) in &mut self.pending_gaps {
            *offset = offset.saturating_sub(count);
        }
        Some(PcmFrame {
            stream_id,
            start_ms,
            samples,
        })
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use crate::adapters::audio::chunk::{CaptureSourceKind, ChunkAssembler};
    use crate::domain::StreamId;

    #[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation)]
    fn sine(rate: u32, frames: usize) -> Vec<f32> {
        (0..frames)
            .map(|index| {
                (index as f64 * 440.0 * std::f64::consts::TAU / f64::from(rate)).sin() as f32 * 0.5
            })
            .collect()
    }

    #[test]
    fn odd_sized_chunks_match_one_shot_reference() {
        let source = sine(48_000, 48_000);
        let expected = resample(&source, 48_000).unwrap();
        let mut stream = StreamingResampler::new(48_000).unwrap();
        let mut actual = Vec::new();
        for chunk in source.chunks(137) {
            actual.extend(stream.push(chunk).unwrap());
        }
        actual.extend(stream.finish().unwrap());
        assert_eq!(actual.len(), expected.len());
        let max_error = actual
            .iter()
            .zip(&expected)
            .map(|(left, right)| (left - right).abs())
            .fold(0_f32, f32::max);
        assert!(max_error < 1.0e-6, "chunk boundary error {max_error}");
    }

    #[test]
    fn native_rate_is_lossless_and_non_finite_is_rejected() {
        let source = sine(16_000, 4_800);
        assert_eq!(resample(&source, 16_000).unwrap(), source);
        assert!(StreamingResampler::new(4_000).is_err());
        let mut stream = StreamingResampler::new(48_000).unwrap();
        assert!(stream.push(&[f32::NAN]).is_err());
        assert!(stream.push(&[f32::INFINITY]).is_err());
    }

    #[test]
    fn discontinuity_resets_filter_and_preserves_timeline_gap() {
        let mut assembler =
            ChunkAssembler::new(CaptureSourceKind::Microphone, StreamId(9), 4, 48_000);
        let mut normalizer = PcmNormalizer::new();
        let first = assembler.assemble(sine(48_000, 4_800));
        normalizer.push_chunk(&first).unwrap();
        normalizer.finish().unwrap();
        let mut total = 0;
        while let Some(frame) = normalizer.pop_frame(StreamId(9), 1_600) {
            total += frame.samples.len();
        }
        assert_eq!(total, 1_600);
        assert_eq!(normalizer.output_cursor(), 1_600);

        // 480 dropped source frames (10 ms at 48 kHz) advance the 16 kHz
        // output cursor by 160 samples without emitting fake PCM for the gap.
        let mut resumed = PcmNormalizer::new();
        let chunk_a = assembler.assemble(sine(48_000, 4_800));
        resumed.push_chunk(&chunk_a).unwrap();
        resumed.finish().unwrap();
        let frame_a = resumed.pop_frame(StreamId(9), 16_000).unwrap();
        assert_eq!(frame_a.start_ms, 100);
        // Starting a normalizer at source sample 4_800 (100 ms) preserves the
        // absolute timeline position: 1_600 initial + 1_600 new samples.
        assert_eq!(resumed.output_cursor(), 3_200);

        assembler.note_dropped(480);
        let chunk_b = assembler.assemble(sine(48_000, 4_800));
        assert!(chunk_b.discontinuity);
        let mut gapped = PcmNormalizer::new();
        gapped.push_chunk(&chunk_a).unwrap();
        gapped.push_chunk(&chunk_b).unwrap();
        gapped.finish().unwrap();
        let first_frame = gapped.pop_frame(StreamId(9), 1_600).unwrap();
        assert_eq!(first_frame.start_ms, 100);
        let second_frame = gapped.pop_frame(StreamId(9), 1_600).unwrap();
        // 4_800 (100 ms) + 480 dropped (10 ms) -> next frame starts at 210 ms;
        // total cursor covers 4_800 + 480 + 4_800 = 10_080 -> 3_360 samples.
        assert_eq!(second_frame.start_ms, 210);
        assert_eq!(gapped.output_cursor(), 4_960);
    }

    #[test]
    fn gap_marker_splits_a_partially_consumed_multiframe_buffer() {
        let mut assembler =
            ChunkAssembler::new(CaptureSourceKind::Microphone, StreamId(5), 1, 48_000);
        let mut normalizer = PcmNormalizer::new();
        normalizer
            .push_chunk(&assembler.assemble(vec![0.1; 4_800]))
            .unwrap();
        assembler.note_dropped(960);
        let after_gap = assembler.assemble(vec![0.2; 4_800]);
        normalizer.push_chunk(&after_gap).unwrap();
        normalizer.finish().unwrap();

        // 4_800 + 960 dropped + 4_800 source samples = 3_520 output samples.
        assert_eq!(normalizer.output_cursor(), 3_520);
        let first = normalizer.pop_frame(StreamId(5), 16_000).unwrap();
        assert_eq!(first.start_ms, 0);
        assert_eq!(first.samples.len(), 1_600);
        // The next frame must split at the gap boundary rather than merging
        // pre-gap and post-gap audio, resuming at 120 ms (sample 1_920).
        let second = normalizer.pop_frame(StreamId(5), 16_000).unwrap();
        assert_eq!(second.start_ms, 120);
        assert_eq!(second.samples.len(), 1_600);
        #[allow(clippy::cast_precision_loss)]
        let mean_second = second.samples.iter().sum::<f32>() / second.samples.len() as f32;
        assert!((mean_second - 0.2).abs() < 0.01, "mean {mean_second}");
        // The 320-sample gap carries no PCM: 1_600 + 1_600 real samples cover
        // the 220 ms timeline (sample index 3_520).
        assert!(normalizer.pop_frame(StreamId(5), 16_000).is_none());
    }
}
