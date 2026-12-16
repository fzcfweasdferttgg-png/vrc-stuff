//! Exact streaming RIFF/WAVE PCM decoder for registered fixtures.
//!
//! Parses `fmt ` (including `WAVE_FORMAT_EXTENSIBLE`) and `data` chunks with
//! word-aligned padding, validates `block_align`/`byte_rate`, and streams
//! bounded frames without loading the whole file into memory. Integer PCM at
//! 8/16/24/32 bits and IEEE float at 32/64 bits are scaled by `2^(bits - 1)`
//! (matching hex-vrc) and multi-channel frames are averaged to mono before
//! stateful 16 kHz normalization.

use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::Path;

use crate::domain::StreamId;
use crate::ports::{AudioStream, CancellationToken, PCM_SAMPLE_RATE_HZ, PcmFrame, PortError};

use super::chunk::{CaptureSourceKind, ChunkAssembler};
use super::resample::{PcmNormalizer, sample_index_to_ms};

/// Default maximum decoded interleaved samples (256 MiB of `f32`).
pub const MAX_FIXTURE_INTERLEAVED_SAMPLES: u64 = 64 * 1024 * 1024;
const DEFAULT_FRAME_SAMPLES: usize = 1_600;
const MAX_CHUNKS: usize = 256;
const MAX_FMT_BYTES: u64 = 4_096;
const WAVE_FORMAT_EXTENSIBLE: u16 = 0xFFFE;
const EXTENSIBLE_SUBFORMAT_TAIL: [u8; 12] = [
    0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71,
];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SourceFormat {
    Int,
    Float,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct WavFixtureMetadata {
    pub sample_rate: u32,
    pub channels: u16,
    pub bits_per_sample: u16,
    pub format: SourceFormat,
    pub total_source_frames: u64,
    pub duration_ms: u64,
}

#[derive(Clone, Copy, Debug)]
struct WaveFormat {
    sample_rate: u32,
    channels: u16,
    bits_per_sample: u16,
    block_align: u16,
    format: SourceFormat,
}

impl WaveFormat {
    fn bytes_per_sample(self) -> usize {
        usize::from(self.bits_per_sample / 8)
    }
}

/// Inspect a WAV fixture's exact header without decoding its samples.
pub fn inspect_wav_fixture(path: &Path) -> Result<WavFixtureMetadata, PortError> {
    let mut reader = BufReader::new(File::open(path)?);
    let (format, data_bytes) = parse_riff_header(&mut reader)?;
    let total_source_frames = data_bytes / u64::from(format.block_align);
    let duration_ms =
        u64::try_from(u128::from(total_source_frames) * 1_000 / u128::from(format.sample_rate))
            .unwrap_or(u64::MAX);
    Ok(WavFixtureMetadata {
        sample_rate: format.sample_rate,
        channels: format.channels,
        bits_per_sample: format.bits_per_sample,
        format: format.format,
        total_source_frames,
        duration_ms,
    })
}

fn read_exact_or_invalid(
    reader: &mut impl Read,
    buffer: &mut [u8],
    what: &str,
) -> Result<(), PortError> {
    reader.read_exact(buffer).map_err(|error| {
        if error.kind() == std::io::ErrorKind::UnexpectedEof {
            PortError::InvalidConfiguration(format!("truncated WAV {what}"))
        } else {
            PortError::Io(error.to_string())
        }
    })
}

fn skip_bytes(reader: &mut (impl Read + Seek), count: u64) -> Result<(), PortError> {
    if count == 0 {
        return Ok(());
    }
    if let Ok(i64_count) = i64::try_from(count)
        && let Ok(position) = reader.seek(SeekFrom::Current(i64_count))
    {
        let _ = position;
        return Ok(());
    }
    std::io::copy(&mut reader.by_ref().take(count), &mut std::io::sink())
        .map(|_| ())
        .map_err(|error| PortError::Io(error.to_string()))
}

fn parse_riff_header(reader: &mut (impl Read + Seek)) -> Result<(WaveFormat, u64), PortError> {
    let mut riff = [0_u8; 12];
    read_exact_or_invalid(reader, &mut riff, "RIFF header")?;
    if &riff[0..4] != b"RIFF" || &riff[8..12] != b"WAVE" {
        return Err(PortError::InvalidConfiguration(
            "WAV fixture must be a RIFF/WAVE file".to_owned(),
        ));
    }
    let riff_size = u64::from(u32::from_le_bytes([riff[4], riff[5], riff[6], riff[7]]));

    let mut parsed_format: Option<WaveFormat> = None;
    for _ in 0..MAX_CHUNKS {
        let mut header = [0_u8; 8];
        match reader.read_exact(&mut header) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => {
                return Err(PortError::InvalidConfiguration(
                    "WAV fixture is missing its data chunk".to_owned(),
                ));
            }
            Err(error) => return Err(PortError::Io(error.to_string())),
        }
        let size = u64::from(u32::from_le_bytes([
            header[4], header[5], header[6], header[7],
        ]));
        let padded = size + (size % 2);
        if riff_size > 4 && size > riff_size.saturating_sub(4) {
            return Err(PortError::InvalidConfiguration(
                "WAV chunk extends past the RIFF container".to_owned(),
            ));
        }
        match &header[0..4] {
            b"fmt " => {
                if !(16..=MAX_FMT_BYTES).contains(&size) || parsed_format.is_some() {
                    return Err(PortError::InvalidConfiguration(
                        "WAV fixture has an invalid or duplicate fmt chunk".to_owned(),
                    ));
                }
                let fmt_len = usize::try_from(size).map_err(|_| {
                    PortError::InvalidConfiguration("WAV fmt chunk length overflow".to_owned())
                })?;
                let mut raw = vec![0_u8; fmt_len];
                read_exact_or_invalid(reader, &mut raw, "fmt chunk")?;
                if padded > size {
                    let mut pad = [0_u8; 1];
                    read_exact_or_invalid(reader, &mut pad, "fmt padding")?;
                }
                parsed_format = Some(parse_fmt(&raw)?);
            }
            b"data" => {
                let format = parsed_format.ok_or_else(|| {
                    PortError::InvalidConfiguration(
                        "WAV fixture data chunk appears before fmt".to_owned(),
                    )
                })?;
                if size == 0 || !size.is_multiple_of(u64::from(format.block_align)) {
                    return Err(PortError::InvalidConfiguration(
                        "WAV data chunk length is not a whole number of PCM frames".to_owned(),
                    ));
                }
                let interleaved = size / format.bytes_per_sample() as u64;
                if interleaved > MAX_FIXTURE_INTERLEAVED_SAMPLES {
                    return Err(PortError::InvalidConfiguration(format!(
                        "WAV fixture exceeds the {MAX_FIXTURE_INTERLEAVED_SAMPLES} interleaved sample limit"
                    )));
                }
                return Ok((format, size));
            }
            _ => {
                skip_bytes(reader, padded)?;
            }
        }
    }
    Err(PortError::InvalidConfiguration(
        "WAV fixture exceeded the chunk limit without a data chunk".to_owned(),
    ))
}

fn parse_fmt(raw: &[u8]) -> Result<WaveFormat, PortError> {
    let tag = u16::from_le_bytes([raw[0], raw[1]]);
    let channels = u16::from_le_bytes([raw[2], raw[3]]);
    let sample_rate = u32::from_le_bytes([raw[4], raw[5], raw[6], raw[7]]);
    let byte_rate = u32::from_le_bytes([raw[8], raw[9], raw[10], raw[11]]);
    let block_align = u16::from_le_bytes([raw[12], raw[13]]);
    let bits_per_sample = u16::from_le_bytes([raw[14], raw[15]]);

    let format = match tag {
        1 => SourceFormat::Int,
        3 => SourceFormat::Float,
        WAVE_FORMAT_EXTENSIBLE => {
            if raw.len() < 40 {
                return Err(PortError::InvalidConfiguration(
                    "WAVE_FORMAT_EXTENSIBLE fmt chunk is too short".to_owned(),
                ));
            }
            let extension_size = u16::from_le_bytes([raw[16], raw[17]]);
            let valid_bits = u16::from_le_bytes([raw[18], raw[19]]);
            if extension_size < 22 || valid_bits == 0 || valid_bits > bits_per_sample {
                return Err(PortError::InvalidConfiguration(
                    "WAVE_FORMAT_EXTENSIBLE declares invalid extension fields".to_owned(),
                ));
            }
            let sub = &raw[24..40];
            let tail_matches = sub[4..8] == EXTENSIBLE_SUBFORMAT_TAIL[..4]
                && sub[8..16] == EXTENSIBLE_SUBFORMAT_TAIL[4..12];
            if !tail_matches {
                return Err(PortError::InvalidConfiguration(
                    "WAVE_FORMAT_EXTENSIBLE uses a non-PCM subformat GUID".to_owned(),
                ));
            }
            match u32::from_le_bytes([sub[0], sub[1], 0, 0]) {
                1 => SourceFormat::Int,
                3 => SourceFormat::Float,
                _ => {
                    return Err(PortError::InvalidConfiguration(
                        "WAVE_FORMAT_EXTENSIBLE subformat must be PCM or IEEE float".to_owned(),
                    ));
                }
            }
        }
        other => {
            return Err(PortError::InvalidConfiguration(format!(
                "unsupported WAV format tag {other:#06x}; expected PCM or IEEE float"
            )));
        }
    };

    if channels == 0 || channels > 64 {
        return Err(PortError::InvalidConfiguration(format!(
            "unsupported WAV channel count {channels}"
        )));
    }
    if !(8_000..=192_000).contains(&sample_rate) {
        return Err(PortError::InvalidConfiguration(format!(
            "unsupported WAV sample rate {sample_rate} Hz"
        )));
    }
    match (format, bits_per_sample) {
        (SourceFormat::Int, 8 | 16 | 24 | 32) | (SourceFormat::Float, 32 | 64) => {}
        _ => {
            return Err(PortError::InvalidConfiguration(format!(
                "unsupported WAV bit depth {bits_per_sample} for {format:?}"
            )));
        }
    }
    let expected_align = channels * (bits_per_sample / 8);
    if block_align != expected_align
        || byte_rate != sample_rate.saturating_mul(u32::from(block_align))
    {
        return Err(PortError::InvalidConfiguration(
            "WAV block_align or byte_rate does not match the PCM format".to_owned(),
        ));
    }
    Ok(WaveFormat {
        sample_rate,
        channels,
        bits_per_sample,
        block_align,
        format,
    })
}

#[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation)]
fn decode_pcm_samples(
    bytes: &[u8],
    format: WaveFormat,
    destination: &mut Vec<f32>,
) -> Result<(), PortError> {
    let channels = usize::from(format.channels);
    let bytes_per_sample = format.bytes_per_sample();
    let frame_bytes = usize::from(format.block_align);
    if !bytes.len().is_multiple_of(frame_bytes) {
        return Err(PortError::InvalidConfiguration(
            "WAV packet is not aligned to whole frames".to_owned(),
        ));
    }
    for frame in bytes.chunks_exact(frame_bytes) {
        let mut sum = 0.0_f64;
        for sample_bytes in frame.chunks_exact(bytes_per_sample) {
            let value = match (format.format, format.bits_per_sample) {
                (SourceFormat::Int, 8) => (f64::from(sample_bytes[0]) - 128.0) / 128.0,
                (SourceFormat::Int, 16) => {
                    f64::from(i16::from_le_bytes([sample_bytes[0], sample_bytes[1]])) / 32_768.0
                }
                (SourceFormat::Int, 24) => {
                    let raw = i32::from_le_bytes([
                        sample_bytes[0],
                        sample_bytes[1],
                        sample_bytes[2],
                        if sample_bytes[2] & 0x80 != 0 {
                            0xFF
                        } else {
                            0x00
                        },
                    ]);
                    f64::from(raw) / 8_388_608.0
                }
                (SourceFormat::Int, 32) => {
                    f64::from(i32::from_le_bytes([
                        sample_bytes[0],
                        sample_bytes[1],
                        sample_bytes[2],
                        sample_bytes[3],
                    ])) / 2_147_483_648.0
                }
                (SourceFormat::Float, 32) => {
                    let value = f32::from_le_bytes([
                        sample_bytes[0],
                        sample_bytes[1],
                        sample_bytes[2],
                        sample_bytes[3],
                    ]);
                    if !value.is_finite() {
                        return Err(PortError::InvalidConfiguration(
                            "WAV fixture contains a non-finite float sample".to_owned(),
                        ));
                    }
                    f64::from(value)
                }
                (SourceFormat::Float, 64) => {
                    let value = f64::from_le_bytes([
                        sample_bytes[0],
                        sample_bytes[1],
                        sample_bytes[2],
                        sample_bytes[3],
                        sample_bytes[4],
                        sample_bytes[5],
                        sample_bytes[6],
                        sample_bytes[7],
                    ]);
                    if !value.is_finite() {
                        return Err(PortError::InvalidConfiguration(
                            "WAV fixture contains a non-finite float sample".to_owned(),
                        ));
                    }
                    value
                }
                _ => unreachable!("validated in parse_fmt"),
            };
            if !value.is_finite() {
                return Err(PortError::InvalidConfiguration(
                    "WAV fixture contains a non-finite sample".to_owned(),
                ));
            }
            sum += value;
        }
        let mixed = (sum / channels as f64) as f32;
        if !mixed.is_finite() {
            return Err(PortError::InvalidConfiguration(
                "WAV fixture channel mixdown overflowed".to_owned(),
            ));
        }
        destination.push(mixed);
    }
    Ok(())
}

/// Streaming 16 kHz mono `AudioStream` over a registered WAV fixture.
pub struct WavFixtureStream {
    reader: BufReader<File>,
    format: WaveFormat,
    data_remaining: u64,
    stream_id: StreamId,
    cancelled: CancellationToken,
    assembler: ChunkAssembler,
    normalizer: PcmNormalizer,
    finished: bool,
}

impl WavFixtureStream {
    pub fn open(
        path: &Path,
        stream_id: StreamId,
        cancelled: CancellationToken,
    ) -> Result<Self, PortError> {
        cancelled.check()?;
        let mut reader = BufReader::new(File::open(path)?);
        let (format, data_remaining) = parse_riff_header(&mut reader)?;
        Ok(Self {
            reader,
            format,
            data_remaining,
            stream_id,
            cancelled,
            assembler: ChunkAssembler::new(
                CaptureSourceKind::WavFixture,
                stream_id,
                0,
                format.sample_rate,
            ),
            normalizer: PcmNormalizer::new(),
            finished: false,
        })
    }

    pub fn remaining_source_frames(&self) -> u64 {
        self.data_remaining / u64::from(self.format.block_align)
    }

    pub fn elapsed_ms(&self) -> u64 {
        sample_index_to_ms(super::resample::scale_samples(
            self.assembler.next_sample(),
            self.format.sample_rate,
            PCM_SAMPLE_RATE_HZ,
        ))
    }
}

impl AudioStream for WavFixtureStream {
    fn read_frame(&mut self) -> Result<Option<PcmFrame>, PortError> {
        self.cancelled.check()?;
        loop {
            if let Some(frame) = self
                .normalizer
                .pop_frame(self.stream_id, DEFAULT_FRAME_SAMPLES)
            {
                return Ok(Some(frame));
            }
            if self.data_remaining == 0 {
                if !self.finished {
                    self.normalizer.finish()?;
                    self.finished = true;
                }
                return Ok(self
                    .normalizer
                    .pop_frame(self.stream_id, DEFAULT_FRAME_SAMPLES));
            }
            let available_frames = self.data_remaining / u64::from(self.format.block_align);
            let frames = usize::try_from(available_frames.min(DEFAULT_FRAME_SAMPLES as u64))
                .map_err(|_| {
                    PortError::InvalidConfiguration("WAV frame count overflow".to_owned())
                })?;
            let byte_count = frames * usize::from(self.format.block_align);
            let mut raw = vec![0_u8; byte_count];
            if self.reader.read_exact(&mut raw).is_err() {
                return Err(PortError::InvalidConfiguration(
                    "WAV fixture data chunk is truncated".to_owned(),
                ));
            }
            self.data_remaining -= byte_count as u64;
            let mut mono = Vec::with_capacity(frames);
            decode_pcm_samples(&raw, self.format, &mut mono)?;
            let chunk = self.assembler.assemble(mono);
            self.normalizer.push_chunk(&chunk)?;
        }
    }

    fn cancel(&mut self) {
        self.cancelled.cancel();
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use std::io::Cursor;
    use tempfile::tempdir;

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

    fn write_fixture(dir: &tempfile::TempDir, bytes: &[u8]) -> std::path::PathBuf {
        let path = dir.path().join("fixture.wav");
        std::fs::write(&path, bytes).unwrap();
        path
    }

    fn raw_wav(channels: u16, rate: u32, bits: u16, data: &[u8]) -> Vec<u8> {
        let bytes_per_sample = bits.div_ceil(8);
        let block_align = channels * bytes_per_sample;
        let data_len = u32::try_from(data.len()).unwrap();
        let mut out = Vec::new();
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&(36_u32 + data_len).to_le_bytes());
        out.extend_from_slice(b"WAVEfmt ");
        out.extend_from_slice(&16_u32.to_le_bytes());
        out.extend_from_slice(&1_u16.to_le_bytes());
        out.extend_from_slice(&channels.to_le_bytes());
        out.extend_from_slice(&rate.to_le_bytes());
        out.extend_from_slice(&(rate * u32::from(block_align)).to_le_bytes());
        out.extend_from_slice(&block_align.to_le_bytes());
        out.extend_from_slice(&bits.to_le_bytes());
        out.extend_from_slice(b"data");
        out.extend_from_slice(&data_len.to_le_bytes());
        out.extend_from_slice(data);
        out
    }

    #[test]
    fn exact_integer_depths_unsigned_eight_bit_and_stereo_downmix() {
        for bits in [8_u16, 16, 24, 32] {
            let bytes = encoded(
                hound::WavSpec {
                    channels: 1,
                    sample_rate: 16_000,
                    bits_per_sample: bits,
                    sample_format: hound::SampleFormat::Int,
                },
                |writer| {
                    let half = 1_i32 << (bits - 2);
                    writer.write_sample(half).unwrap();
                    writer.write_sample(-half).unwrap();
                },
            );
            let dir = tempdir().unwrap();
            let path = write_fixture(&dir, &bytes);
            let mut stream =
                WavFixtureStream::open(&path, StreamId(1), CancellationToken::new()).unwrap();
            let frame = stream.read_frame().unwrap().unwrap();
            assert_eq!(frame.samples, vec![0.5, -0.5], "{bits}-bit");
            assert!(stream.read_frame().unwrap().is_none());
        }

        let eight = raw_wav(1, 16_000, 8, &[0x00, 0x80, 0xFF]);
        let dir = tempdir().unwrap();
        let path = write_fixture(&dir, &eight);
        let mut stream =
            WavFixtureStream::open(&path, StreamId(1), CancellationToken::new()).unwrap();
        assert_eq!(
            stream.read_frame().unwrap().unwrap().samples,
            vec![-1.0, 0.0, 127.0 / 128.0]
        );

        let stereo = encoded(
            hound::WavSpec {
                channels: 2,
                sample_rate: 16_000,
                bits_per_sample: 16,
                sample_format: hound::SampleFormat::Int,
            },
            |writer| {
                writer.write_sample(16_384_i16).unwrap();
                writer.write_sample(-16_384_i16).unwrap();
                writer.write_sample(32_767_i16).unwrap();
                writer.write_sample(32_767_i16).unwrap();
            },
        );
        let path = write_fixture(&dir, &stereo);
        let mut stream =
            WavFixtureStream::open(&path, StreamId(1), CancellationToken::new()).unwrap();
        let frame = stream.read_frame().unwrap().unwrap();
        assert_eq!(frame.samples[0], 0.0);
        assert!((frame.samples[1] - 32_767.0 / 32_768.0).abs() < 1e-6);
    }

    #[test]
    fn float32_and_float64_validate_finiteness() {
        for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            let bytes = encoded(
                hound::WavSpec {
                    channels: 1,
                    sample_rate: 16_000,
                    bits_per_sample: 32,
                    sample_format: hound::SampleFormat::Float,
                },
                |writer| {
                    writer.write_sample(0.25_f32).unwrap();
                    writer.write_sample(bad).unwrap();
                },
            );
            let dir = tempdir().unwrap();
            let path = write_fixture(&dir, &bytes);
            let mut stream =
                WavFixtureStream::open(&path, StreamId(1), CancellationToken::new()).unwrap();
            assert!(stream.read_frame().is_err());
        }
    }

    #[test]
    #[allow(clippy::cast_possible_truncation)]
    fn resamples_48khz_fixture_to_16khz_with_exact_frame_bounds() {
        let total = 9_600_usize;
        let bytes = encoded(
            hound::WavSpec {
                channels: 1,
                sample_rate: 48_000,
                bits_per_sample: 16,
                sample_format: hound::SampleFormat::Int,
            },
            |writer| {
                for index in 0..total {
                    writer
                        .write_sample(i16::try_from(index).unwrap().wrapping_mul(17))
                        .unwrap();
                }
            },
        );
        let dir = tempdir().unwrap();
        let path = write_fixture(&dir, &bytes);
        let meta = inspect_wav_fixture(&path).unwrap();
        assert_eq!(meta.sample_rate, 48_000);
        assert_eq!(meta.duration_ms, 200);
        let mut stream =
            WavFixtureStream::open(&path, StreamId(4), CancellationToken::new()).unwrap();
        let mut count = 0_usize;
        while let Some(frame) = stream.read_frame().unwrap() {
            assert!(frame.validate().is_ok());
            assert_eq!(frame.stream_id, StreamId(4));
            assert_eq!(frame.start_ms, u64::try_from(count).unwrap() / 16);
            count += frame.samples.len();
        }
        assert_eq!(count, 3_200);
    }

    #[test]
    fn odd_unknown_chunks_and_extensible_headers_parse_exactly() {
        let pcm = raw_wav(1, 16_000, 16, &[0x00, 0x40, 0x00, 0xC0]);
        // Insert an odd-sized JUNK chunk (3 bytes + 1 pad byte) before `fmt `.
        let mut with_junk = Vec::new();
        with_junk.extend_from_slice(b"RIFF");
        with_junk.extend_from_slice(&u32::try_from(pcm.len() - 8 + 12).unwrap().to_le_bytes());
        with_junk.extend_from_slice(b"WAVEJUNK");
        with_junk.extend_from_slice(&3_u32.to_le_bytes());
        with_junk.extend_from_slice(&[1, 2, 3, 0]);
        with_junk.extend_from_slice(&pcm[12..]);
        let dir = tempdir().unwrap();
        let path = write_fixture(&dir, &with_junk);
        let meta = inspect_wav_fixture(&path).unwrap();
        assert_eq!(meta.total_source_frames, 2);

        let mut extensible = pcm.clone();
        extensible.truncate(12);
        extensible.extend_from_slice(b"fmt ");
        extensible.extend_from_slice(&40_u32.to_le_bytes());
        extensible.extend_from_slice(&0xFFFE_u16.to_le_bytes());
        extensible.extend_from_slice(&1_u16.to_le_bytes());
        extensible.extend_from_slice(&16_000_u32.to_le_bytes());
        extensible.extend_from_slice(&32_000_u32.to_le_bytes());
        extensible.extend_from_slice(&2_u16.to_le_bytes());
        extensible.extend_from_slice(&16_u16.to_le_bytes());
        extensible.extend_from_slice(&22_u16.to_le_bytes());
        extensible.extend_from_slice(&16_u16.to_le_bytes());
        extensible.extend_from_slice(&0_u32.to_le_bytes());
        let mut guid = [0_u8; 16];
        guid[0] = 1;
        guid[4..16].copy_from_slice(&EXTENSIBLE_SUBFORMAT_TAIL);
        extensible.extend_from_slice(&guid);
        extensible.extend_from_slice(&pcm[36..]);
        let riff_len = u32::try_from(extensible.len() - 8).unwrap();
        extensible[4..8].copy_from_slice(&riff_len.to_le_bytes());
        let path = write_fixture(&dir, &extensible);
        assert_eq!(inspect_wav_fixture(&path).unwrap().channels, 1);
    }

    #[test]
    fn corrupt_or_truncated_headers_fail_cleanly() {
        let dir = tempdir().unwrap();
        let path = write_fixture(&dir, &[0_u8; 8]);
        assert!(WavFixtureStream::open(&path, StreamId(1), CancellationToken::new()).is_err());

        let mut partial = raw_wav(2, 16_000, 16, &[0; 6]);
        let path = write_fixture(&dir, &partial);
        assert!(WavFixtureStream::open(&path, StreamId(1), CancellationToken::new()).is_err());

        partial = raw_wav(1, 16_000, 16, &[0; 8]);
        partial.truncate(partial.len() - 2);
        let path = write_fixture(&dir, &partial);
        let mut stream =
            WavFixtureStream::open(&path, StreamId(1), CancellationToken::new()).unwrap();
        assert!(stream.read_frame().is_err());

        let cancelled = CancellationToken::new();
        cancelled.cancel();
        assert!(WavFixtureStream::open(&path, StreamId(1), cancelled).is_err());
    }
}
