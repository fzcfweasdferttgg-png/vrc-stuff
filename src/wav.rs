//! WAV decoding to mono `f32` at the original sample rate.
//!
//! Supports integer PCM at 8, 16, 24 and 32 bits and 32-bit IEEE float.
//! Integer scaling follows Hex 3.6.1 (`local_transcriber.rs`): hound yields
//! integer PCM at its own depth (8-bit in ±128 because WAV 8-bit is unsigned
//! on disk, 24-bit in ±2^23), so full scale is `2^(bits - 1)`. Resampling is
//! a separate concern and is not done here.

use std::fmt;
use std::io::{BufReader, Read, Seek};
use std::path::Path;

/// Default bound on total interleaved samples accepted by [`decode_mono`]
/// (64 Mi samples, i.e. 256 MiB of decoded `f32` across all channels).
pub const MAX_TOTAL_SAMPLES: u64 = 64 * 1024 * 1024;

/// Sample encoding of the source WAV file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceFormat {
    /// Integer PCM (`WAVE_FORMAT_PCM`).
    Int,
    /// IEEE float (`WAVE_FORMAT_IEEE_FLOAT`).
    Float,
}

/// A decoded WAV file: mono samples plus the source metadata.
#[derive(Debug)]
pub struct DecodedWav {
    /// Mono mixdown, one value per frame, each validated to be finite.
    pub samples: Vec<f32>,
    /// Original sample rate in Hz (no resampling is performed).
    pub sample_rate: u32,
    /// Channel count of the source file.
    pub channels: u16,
    /// Bits per sample of the source file.
    pub bits_per_sample: u16,
    /// Encoding of the source file.
    pub format: SourceFormat,
}

/// Why decoding failed.
#[derive(Debug)]
pub enum WavError {
    /// The header or sample data could not be parsed.
    Malformed(String),
    /// Bit depth not supported for the file's sample format.
    UnsupportedBitDepth { format: SourceFormat, bits: u16 },
    /// The header declares zero channels.
    NoChannels,
    /// The header declares a zero sample rate.
    ZeroSampleRate,
    /// The file contains no samples.
    NoSamples,
    /// The sample count is not a whole number of frames.
    PartialFrame { samples: u64, channels: u16 },
    /// The file exceeds the sample limit.
    TooLarge { samples: u64, limit: u64 },
    /// A sample (or a downmixed frame) is NaN or infinite.
    NonFinite { index: usize },
}

impl fmt::Display for WavError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            WavError::Malformed(reason) => write!(f, "malformed WAV: {reason}"),
            WavError::UnsupportedBitDepth { format, bits } => {
                write!(f, "unsupported WAV bit depth: {bits} ({format:?})")
            }
            WavError::NoChannels => write!(f, "the WAV file has no channels"),
            WavError::ZeroSampleRate => write!(f, "the WAV file has a zero sample rate"),
            WavError::NoSamples => write!(f, "the WAV file has no samples"),
            WavError::PartialFrame { samples, channels } => write!(
                f,
                "the WAV file holds {samples} samples, not a whole number of {channels}-channel frames"
            ),
            WavError::TooLarge { samples, limit } => {
                write!(
                    f,
                    "the WAV file holds {samples} samples, over the {limit} limit"
                )
            }
            WavError::NonFinite { index } => write!(f, "sample {index} is NaN or infinite"),
        }
    }
}

impl std::error::Error for WavError {}

/// Decodes a WAV stream to mono `f32` under [`MAX_TOTAL_SAMPLES`].
pub fn decode_mono(reader: impl Read + Seek) -> Result<DecodedWav, WavError> {
    decode_mono_with_limit(reader, MAX_TOTAL_SAMPLES)
}

/// Decodes a WAV file from disk to mono `f32` under [`MAX_TOTAL_SAMPLES`].
pub fn decode_mono_path(path: &Path) -> Result<DecodedWav, WavError> {
    let file = std::fs::File::open(path).map_err(|error| {
        WavError::Malformed(format!("could not open {}: {error}", path.display()))
    })?;
    decode_mono(BufReader::new(file))
}

/// Decodes a WAV stream to mono `f32`, rejecting files whose declared or
/// actual interleaved sample count exceeds `limit`.
pub fn decode_mono_with_limit(
    reader: impl Read + Seek,
    limit: u64,
) -> Result<DecodedWav, WavError> {
    let mut wav =
        hound::WavReader::new(reader).map_err(|error| WavError::Malformed(error.to_string()))?;
    let spec = wav.spec();
    if spec.channels == 0 {
        return Err(WavError::NoChannels);
    }
    if spec.sample_rate == 0 {
        return Err(WavError::ZeroSampleRate);
    }
    let format = match spec.sample_format {
        hound::SampleFormat::Int => SourceFormat::Int,
        hound::SampleFormat::Float => SourceFormat::Float,
    };
    match (format, spec.bits_per_sample) {
        (SourceFormat::Int, 8 | 16 | 24 | 32) | (SourceFormat::Float, 32) => {}
        (format, bits) => return Err(WavError::UnsupportedBitDepth { format, bits }),
    }

    let channels = u64::from(spec.channels);
    let declared = u64::from(wav.len());
    if declared == 0 {
        return Err(WavError::NoSamples);
    }
    if declared > limit {
        return Err(WavError::TooLarge {
            samples: declared,
            limit,
        });
    }
    if !declared.is_multiple_of(channels) {
        return Err(WavError::PartialFrame {
            samples: declared,
            channels: spec.channels,
        });
    }

    let mut interleaved: Vec<f32> = Vec::with_capacity(declared.min(1 << 20) as usize);
    match format {
        SourceFormat::Float => {
            for (index, sample) in wav.samples::<f32>().enumerate() {
                let value = sample.map_err(|error| WavError::Malformed(error.to_string()))?;
                if !value.is_finite() {
                    return Err(WavError::NonFinite { index });
                }
                interleaved.push(value);
            }
        }
        SourceFormat::Int => {
            let scale = 2_f64.powi(i32::from(spec.bits_per_sample) - 1);
            for sample in wav.samples::<i32>() {
                let value = sample.map_err(|error| WavError::Malformed(error.to_string()))?;
                interleaved.push((f64::from(value) / scale) as f32);
            }
        }
    }
    let actual = interleaved.len() as u64;
    if actual == 0 {
        return Err(WavError::NoSamples);
    }
    if actual > limit {
        return Err(WavError::TooLarge {
            samples: actual,
            limit,
        });
    }
    if !actual.is_multiple_of(channels) {
        return Err(WavError::PartialFrame {
            samples: actual,
            channels: spec.channels,
        });
    }

    let channels = channels as usize;
    let mut samples = Vec::with_capacity(interleaved.len() / channels);
    for frame in interleaved.chunks_exact(channels) {
        let mixed = frame.iter().sum::<f32>() / channels as f32;
        if !mixed.is_finite() {
            return Err(WavError::NonFinite {
                index: samples.len(),
            });
        }
        samples.push(mixed);
    }

    Ok(DecodedWav {
        samples,
        sample_rate: spec.sample_rate,
        channels: spec.channels,
        bits_per_sample: spec.bits_per_sample,
        format,
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use std::io::Cursor;

    fn encoded(
        spec: hound::WavSpec,
        write: impl FnOnce(&mut hound::WavWriter<&mut Cursor<Vec<u8>>>),
    ) -> Vec<u8> {
        let mut cursor = Cursor::new(Vec::new());
        let mut writer = hound::WavWriter::new(&mut cursor, spec).unwrap();
        write(&mut writer);
        writer.finalize().unwrap();
        cursor.into_inner()
    }

    fn spec(channels: u16, bits: u16, format: hound::SampleFormat) -> hound::WavSpec {
        hound::WavSpec {
            channels,
            sample_rate: 16_000,
            bits_per_sample: bits,
            sample_format: format,
        }
    }

    /// A hand-built PCM WAV so tests do not depend on hound's writer
    /// conventions (8-bit unsigned bytes, odd bit depths, zero channels).
    fn raw_wav(channels: u16, rate: u32, bits: u16, data: &[u8]) -> Vec<u8> {
        let bytes = bits.div_ceil(8);
        let block_align = channels * bytes;
        let mut out = Vec::new();
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&(36 + data.len() as u32).to_le_bytes());
        out.extend_from_slice(b"WAVEfmt ");
        out.extend_from_slice(&16_u32.to_le_bytes());
        out.extend_from_slice(&1_u16.to_le_bytes()); // WAVE_FORMAT_PCM
        out.extend_from_slice(&channels.to_le_bytes());
        out.extend_from_slice(&rate.to_le_bytes());
        out.extend_from_slice(&(rate * u32::from(block_align)).to_le_bytes());
        out.extend_from_slice(&block_align.to_le_bytes());
        out.extend_from_slice(&bits.to_le_bytes());
        out.extend_from_slice(b"data");
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(data);
        out
    }

    fn decode(bytes: Vec<u8>) -> Result<DecodedWav, WavError> {
        decode_mono(Cursor::new(bytes))
    }

    #[test]
    fn eight_bit_wav_bytes_are_unsigned() {
        let decoded = decode(raw_wav(1, 8_000, 8, &[0x00, 0x80, 0xFF])).unwrap();
        assert_eq!(decoded.samples, vec![-1.0, 0.0, 127.0 / 128.0]);
        assert_eq!(decoded.sample_rate, 8_000);
        assert_eq!(decoded.channels, 1);
        assert_eq!(decoded.bits_per_sample, 8);
        assert_eq!(decoded.format, SourceFormat::Int);
    }

    #[test]
    fn every_integer_depth_reads_at_its_own_full_scale() {
        for bits in [8, 16, 24, 32] {
            let half_scale = 1_i32 << (bits - 2);
            let bytes = encoded(spec(1, bits, hound::SampleFormat::Int), |writer| {
                writer.write_sample(half_scale).unwrap();
                writer.write_sample(-half_scale).unwrap();
            });
            let decoded = decode(bytes).unwrap();
            assert_eq!(decoded.samples, vec![0.5, -0.5], "{bits}-bit");
        }
    }

    #[test]
    fn twenty_four_bit_scaling_is_exact() {
        let bytes = encoded(spec(1, 24, hound::SampleFormat::Int), |writer| {
            for value in [4_194_304_i32, -8_388_608, 8_388_607, 0] {
                writer.write_sample(value).unwrap();
            }
        });
        let decoded = decode(bytes).unwrap();
        let expected = [4_194_304_f64, -8_388_608.0, 8_388_607.0, 0.0]
            .map(|value| (value / 8_388_608.0) as f32);
        assert_eq!(decoded.samples, expected);
        assert_eq!(decoded.samples[0], 0.5);
        assert_eq!(decoded.samples[1], -1.0);
    }

    #[test]
    fn float_mono_passes_through() {
        let bytes = encoded(spec(1, 32, hound::SampleFormat::Float), |writer| {
            writer.write_sample(0.25_f32).unwrap();
            writer.write_sample(-0.75_f32).unwrap();
        });
        let decoded = decode(bytes).unwrap();
        assert_eq!(decoded.samples, vec![0.25, -0.75]);
        assert_eq!(decoded.format, SourceFormat::Float);
        assert_eq!(decoded.bits_per_sample, 32);
    }

    #[test]
    fn stereo_downmixes_to_the_average() {
        let bytes = encoded(spec(2, 16, hound::SampleFormat::Int), |writer| {
            writer.write_sample(16_384_i16).unwrap(); // 0.5
            writer.write_sample(-16_384_i16).unwrap(); // -0.5
            writer.write_sample(32_767_i16).unwrap();
            writer.write_sample(32_767_i16).unwrap();
        });
        let decoded = decode(bytes).unwrap();
        assert_eq!(decoded.samples.len(), 2);
        assert_eq!(decoded.samples[0], 0.0);
        assert!((decoded.samples[1] - 32_767.0 / 32_768.0).abs() < 1e-6);
        assert_eq!(decoded.channels, 2);
    }

    #[test]
    fn multichannel_downmixes_to_the_average() {
        let bytes = encoded(spec(4, 16, hound::SampleFormat::Int), |writer| {
            for value in [8_192_i16, 16_384, 24_576, -8_192] {
                writer.write_sample(value).unwrap();
            }
        });
        let decoded = decode(bytes).unwrap();
        let expected = (0.25 + 0.5 + 0.75 - 0.25) / 4.0;
        assert_eq!(decoded.samples, vec![expected as f32]);
        assert_eq!(decoded.channels, 4);
    }

    #[test]
    fn empty_data_is_rejected() {
        let bytes = encoded(spec(1, 16, hound::SampleFormat::Int), |_| {});
        assert!(matches!(decode(bytes), Err(WavError::NoSamples)));
    }

    #[test]
    fn zero_channels_are_rejected() {
        let result = decode(raw_wav(0, 8_000, 8, &[0x80]));
        assert!(matches!(
            result,
            Err(WavError::NoChannels) | Err(WavError::Malformed(_))
        ));
    }

    #[test]
    fn zero_sample_rate_is_rejected() {
        let result = decode(raw_wav(1, 0, 8, &[0x80]));
        assert!(matches!(
            result,
            Err(WavError::ZeroSampleRate) | Err(WavError::Malformed(_))
        ));
    }

    #[test]
    fn unsupported_bit_depth_is_rejected() {
        let result = decode(raw_wav(1, 8_000, 64, &[0; 8]));
        assert!(matches!(
            result,
            Err(WavError::UnsupportedBitDepth {
                format: SourceFormat::Int,
                bits: 64
            })
        ));
        // hound itself refuses bit depths that are not a whole number of bytes.
        let result = decode(raw_wav(1, 8_000, 20, &[0, 0, 0]));
        assert!(matches!(result, Err(WavError::Malformed(_))));
    }

    #[test]
    fn nan_and_infinity_are_rejected() {
        for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            let bytes = encoded(spec(1, 32, hound::SampleFormat::Float), |writer| {
                writer.write_sample(0.5_f32).unwrap();
                writer.write_sample(bad).unwrap();
            });
            assert!(matches!(
                decode(bytes),
                Err(WavError::NonFinite { index: 1 })
            ));
        }
    }

    #[test]
    fn overflowing_downmix_is_rejected() {
        let bytes = encoded(spec(2, 32, hound::SampleFormat::Float), |writer| {
            writer.write_sample(f32::MAX).unwrap();
            writer.write_sample(f32::MAX).unwrap();
        });
        assert!(matches!(
            decode(bytes),
            Err(WavError::NonFinite { index: 0 })
        ));
    }

    #[test]
    fn sample_limit_is_enforced() {
        let bytes = encoded(spec(2, 16, hound::SampleFormat::Int), |writer| {
            for _ in 0..8 {
                writer.write_sample(0_i16).unwrap();
            }
        });
        let result = decode_mono_with_limit(Cursor::new(bytes), 4);
        assert!(matches!(
            result,
            Err(WavError::TooLarge {
                samples: 8,
                limit: 4
            })
        ));
    }

    #[test]
    fn partial_frame_is_rejected() {
        // Three 16-bit samples for a stereo file. hound refuses the data
        // chunk length at parse; the `PartialFrame` checks in `decode_mono`
        // stay as a defensive net behind it.
        let bytes = raw_wav(2, 16_000, 16, &[0; 6]);
        assert!(matches!(
            decode(bytes),
            Err(WavError::PartialFrame { .. }) | Err(WavError::Malformed(_))
        ));
    }

    #[test]
    fn garbage_is_rejected() {
        assert!(matches!(decode(vec![0; 16]), Err(WavError::Malformed(_))));
    }
}
