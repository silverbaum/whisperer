//! WAV, and shrinking a recording before upload: trim silence and compress it.
//!
//! Both steps are optional and can only help: if anything goes wrong, the original WAV is sent.
//! Formats are open and royalty-free: FLAC (lossless), and Opus or Vorbis in an Ogg container.

use std::fmt;
use std::io::Cursor;
use std::num::{NonZeroU8, NonZeroU32};

pub const FORMATS: [&str; 4] = ["wav", "flac", "opus", "vorbis"];

const FRAME_S: f64 = 0.02; // loudness is measured per 20 ms frame
const PAD_S: f64 = 0.3; // silence kept before the first and after the last speech
const MAX_PAUSE_S: f64 = 1.0; // longer pauses inside the speech are shortened to this
const MIN_SPEECH_S: f64 = 0.06; // louder bursts shorter than this (a key click) aren't speech
const OPUS_BITRATE_BPS: i32 = 32_000; // matches libsndfile compression_level=0.9 (≈ 32 kbit/s mono)
const VORBIS_QUALITY: f32 = 0.3; // matches libsndfile compression_level=0.7 (1 - 0.7; ≈ 36 kbit/s mono)

const WAVE_FORMAT_PCM: u16 = 1;
const WAVE_FORMAT_EXTENSIBLE: u16 = 0xFFFE;
const KSDATAFORMAT_SUBTYPE_PCM: [u8; 16] =
    [0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71];

/// What the STT API calls each format (Opus and Vorbis travel in an Ogg container).
pub fn api_format(fmt: &str) -> &'static str {
    match fmt {
        "flac" => "flac",
        "opus" | "vorbis" => "ogg",
        _ => "wav",
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AudioError {
    /// The input isn't a 16-bit mono WAV like the recorder writes (e.g. a file given to
    /// `whisperer transcribe`): it is sent as it is.
    NotARecording(String),
    Encode(String),
}

impl fmt::Display for AudioError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            AudioError::NotARecording(e) | AudioError::Encode(e) => f.write_str(e),
        }
    }
}
impl std::error::Error for AudioError {}

fn read_u16_le(b: &[u8], off: usize) -> Option<u16> {
    Some(u16::from_le_bytes(b.get(off..off + 2)?.try_into().ok()?))
}

fn read_u32_le(b: &[u8], off: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(off..off + 4)?.try_into().ok()?))
}

/// (samples, sample rate) of a 16-bit mono PCM WAV; NotARecording for anything else.
pub fn decode_wav(wav: &[u8]) -> Result<(Vec<i16>, u32), AudioError> {
    let not_rec = |msg: &str| AudioError::NotARecording(msg.to_string());
    if wav.get(0..4) != Some(b"RIFF") {
        return Err(not_rec("file does not start with RIFF id"));
    }
    let riff_size = read_u32_le(wav, 4).ok_or_else(|| not_rec("unexpected EOF"))?;
    // Match Python's wave._Chunk: sub-chunks are bounded by both the RIFF chunk size and EOF.
    let riff_end = wav.len().min(8usize.saturating_add(riff_size as usize));
    if riff_end < 12 || &wav[8..12] != b"WAVE" {
        return Err(not_rec("not a WAVE file"));
    }

    let mut fmt: Option<(u16, u16, u32)> = None; // (channels, sampwidth, sample_rate)
    let mut pos = 12usize;
    while pos + 8 <= riff_end {
        let tag = &wav[pos..pos + 4];
        let size = read_u32_le(wav, pos + 4).unwrap_or(0) as usize;
        let body_start = pos + 8;
        let body_end = riff_end.min(body_start.saturating_add(size));

        if tag == b"fmt " {
            let body = &wav[body_start..body_end];
            if body.len() < 16 {
                return Err(not_rec("unexpected EOF"));
            }
            let format_tag = read_u16_le(body, 0).unwrap_or(0);
            let channels = read_u16_le(body, 2).unwrap_or(0);
            let sample_rate = read_u32_le(body, 4).unwrap_or(0);
            let bits = read_u16_le(body, 14).unwrap_or(0);
            match format_tag {
                WAVE_FORMAT_PCM => {}
                WAVE_FORMAT_EXTENSIBLE => {
                    if body.len() < 40 {
                        return Err(not_rec("unexpected EOF"));
                    }
                    if body[24..40] != KSDATAFORMAT_SUBTYPE_PCM {
                        return Err(not_rec("unknown extended format"));
                    }
                }
                other => return Err(AudioError::NotARecording(format!("unknown format: {other}"))),
            }
            let sampwidth = bits.div_ceil(8);
            if sampwidth == 0 {
                return Err(not_rec("bad sample width"));
            }
            if channels == 0 {
                return Err(not_rec("bad # of channels"));
            }
            fmt = Some((channels, sampwidth, sample_rate));
        } else if tag == b"data" {
            let Some((channels, sampwidth, sample_rate)) = fmt else {
                return Err(not_rec("data chunk before fmt chunk"));
            };
            if sampwidth != 2 || channels != 1 {
                return Err(not_rec("expected 16-bit mono WAV"));
            }
            if sample_rate == 0 {
                return Err(not_rec("bad sample rate"));
            }
            // Like Python's wave module: nframes = chunksize // framesize, then read up to EOF.
            let framesize = (channels as usize) * (sampwidth as usize);
            let want_bytes = (size / framesize).saturating_mul(framesize);
            let raw = &wav[body_start..riff_end.min(body_start.saturating_add(want_bytes))];
            if !raw.len().is_multiple_of(2) {
                return Err(not_rec("buffer size must be a multiple of element size"));
            }
            let samples = raw.as_chunks::<2>().0.iter().map(|&c| i16::from_le_bytes(c)).collect();
            return Ok((samples, sample_rate));
        }

        // RIFF chunks are padded to even byte boundaries.
        pos = body_start.saturating_add(size).saturating_add(size & 1);
    }

    Err(not_rec("fmt chunk and/or data chunk missing"))
}

pub fn encode_wav(samples: &[i16], sample_rate: u32) -> Vec<u8> {
    let data_bytes = (samples.len().saturating_mul(2)).min(u32::MAX as usize - 36) as u32;
    let mut out = Vec::with_capacity(44 + data_bytes as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data_bytes).to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&WAVE_FORMAT_PCM.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&(sample_rate.saturating_mul(2)).to_le_bytes());
    out.extend_from_slice(&2u16.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_bytes.to_le_bytes());
    for &s in &samples[..(data_bytes as usize / 2)] {
        out.extend_from_slice(&s.to_le_bytes());
    }
    out
}

fn encode_flac(samples: &[i16], sample_rate: u32) -> Result<Vec<u8>, AudioError> {
    use flacenc::bitsink::ByteSink;
    use flacenc::component::BitRepr;
    use flacenc::config::Encoder;
    use flacenc::error::Verify;
    use flacenc::source::MemSource;

    if sample_rate == 0 {
        return Err(AudioError::Encode("sample rate must be positive".into()));
    }
    let mut cfg = Encoder::default();
    cfg.multithread = false;
    let config = cfg.into_verified().map_err(|(_, e)| AudioError::Encode(format!("{e:?}")))?;
    let pcm: Vec<i32> = samples.iter().map(|&s| i32::from(s)).collect();
    let source = MemSource::from_samples(&pcm, 1, 16, sample_rate as usize);
    let mut stream = flacenc::encode_with_fixed_block_size(&config, source, config.block_size)
        .map_err(|e| AudioError::Encode(format!("{e:?}")))?;
    // flacenc's add_frame lowers min_block_size to the trailing partial frame's length, which
    // violates the FLAC spec (min_block_size >= 16; last frame is exempt) when len % 4096 < 16.
    stream
        .stream_info_mut()
        .set_block_sizes(config.block_size, config.block_size)
        .map_err(|e| AudioError::Encode(format!("{e:?}")))?;
    let mut sink = ByteSink::new();
    stream.write(&mut sink).map_err(|e| AudioError::Encode(format!("{e:?}")))?;
    Ok(sink.into_inner())
}

struct OpusEncoderGuard(*mut unsafe_libopus::OpusEncoder);

impl Drop for OpusEncoderGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { unsafe_libopus::opus_encoder_destroy(self.0) };
        }
    }
}

fn encode_opus(samples: &[i16], sample_rate: u32) -> Result<Vec<u8>, AudioError> {
    use ogg::writing::{PacketWriteEndInfo, PacketWriter};
    use unsafe_libopus::{
        OPUS_APPLICATION_AUDIO, OPUS_GET_LOOKAHEAD_REQUEST, OPUS_OK, OPUS_SET_BITRATE_REQUEST, opus_encode,
        opus_encoder_create, opus_encoder_ctl,
    };

    if !matches!(sample_rate, 8000 | 12000 | 16000 | 24000 | 48000) {
        return Err(AudioError::Encode(
            "Opus only supports sample rates of 8000, 12000, 16000, 24000, and 48000.".into(),
        ));
    }
    let scale48 = u64::from(48_000 / sample_rate);
    let frame_samples = (sample_rate / 50) as usize; // 20 ms frame
    let frame_48k = 960u64;

    let mut err = 0i32;
    let raw_enc = unsafe { opus_encoder_create(sample_rate as i32, 1, OPUS_APPLICATION_AUDIO, &mut err) };
    if err != OPUS_OK || raw_enc.is_null() {
        return Err(AudioError::Encode(format!("opus_encoder_create failed: {err}")));
    }
    let enc = OpusEncoderGuard(raw_enc);

    let rc = unsafe { opus_encoder_ctl!(enc.0, OPUS_SET_BITRATE_REQUEST, OPUS_BITRATE_BPS) };
    if rc != OPUS_OK {
        return Err(AudioError::Encode(format!("opus set bitrate failed: {rc}")));
    }
    let mut lookahead = 0i32;
    let rc = unsafe { opus_encoder_ctl!(enc.0, OPUS_GET_LOOKAHEAD_REQUEST, &mut lookahead) };
    if rc != OPUS_OK || lookahead < 0 {
        return Err(AudioError::Encode(format!("opus get lookahead failed: {rc}")));
    }
    let lookahead = lookahead as usize;
    let pre_skip = (lookahead as u64) * scale48;
    let pre_skip_u16 = u16::try_from(pre_skip).map_err(|_| AudioError::Encode("opus pre-skip overflow".into()))?;

    let mut writer = PacketWriter::new(Vec::new());
    let serial = 1u32;

    // RFC 7845 OpusHead (19 bytes, mono, channel mapping family 0).
    let mut head = Vec::with_capacity(19);
    head.extend_from_slice(b"OpusHead");
    head.push(1); // version
    head.push(1); // channels
    head.extend_from_slice(&pre_skip_u16.to_le_bytes());
    head.extend_from_slice(&sample_rate.to_le_bytes());
    head.extend_from_slice(&0i16.to_le_bytes()); // output gain
    head.push(0); // channel mapping family
    writer.write_packet(head, serial, PacketWriteEndInfo::EndPage, 0).map_err(|e| AudioError::Encode(e.to_string()))?;

    // RFC 7845 OpusTags.
    let vendor = b"whisperer";
    let mut tags = Vec::with_capacity(16 + vendor.len());
    tags.extend_from_slice(b"OpusTags");
    tags.extend_from_slice(&(vendor.len() as u32).to_le_bytes());
    tags.extend_from_slice(vendor);
    tags.extend_from_slice(&0u32.to_le_bytes());
    writer.write_packet(tags, serial, PacketWriteEndInfo::EndPage, 0).map_err(|e| AudioError::Encode(e.to_string()))?;

    // Pad with lookahead zeros so the encoder flushes the tail of the input, then round up to full
    // 20 ms frames; the final granule position trims the decoder back to the exact input length.
    let total_to_feed = samples.len() + lookahead;
    let num_frames = total_to_feed.div_ceil(frame_samples).max(1);
    let final_granule = pre_skip + (samples.len() as u64) * scale48;
    let mut frame_buf = vec![0i16; frame_samples];
    let mut pkt_buf = [0u8; 4000];

    for k in 0..num_frames {
        let start = k * frame_samples;
        frame_buf.fill(0);
        if start < samples.len() {
            let take = (samples.len() - start).min(frame_samples);
            frame_buf[..take].copy_from_slice(&samples[start..start + take]);
        }
        let n = unsafe {
            opus_encode(enc.0, frame_buf.as_ptr(), frame_samples as i32, pkt_buf.as_mut_ptr(), pkt_buf.len() as i32)
        };
        if n < 0 {
            return Err(AudioError::Encode(format!("opus_encode failed: {n}")));
        }
        let is_last = k + 1 == num_frames;
        let absgp = if is_last { final_granule } else { (k as u64 + 1) * frame_48k };
        let end_info = if is_last {
            PacketWriteEndInfo::EndStream
        } else if (k + 1) % 50 == 0 {
            PacketWriteEndInfo::EndPage
        } else {
            PacketWriteEndInfo::NormalPacket
        };
        writer
            .write_packet(pkt_buf[..n as usize].to_vec(), serial, end_info, absgp)
            .map_err(|e| AudioError::Encode(e.to_string()))?;
    }

    Ok(writer.into_inner())
}

fn encode_vorbis(samples: &[i16], sample_rate: u32) -> Result<Vec<u8>, AudioError> {
    use vorbis_rs::{VorbisBitrateManagementStrategy, VorbisEncoderBuilder};

    let freq = NonZeroU32::new(sample_rate).ok_or_else(|| AudioError::Encode("sample rate must be positive".into()))?;
    let channels = NonZeroU8::new(1).ok_or_else(|| AudioError::Encode("invalid channel count".into()))?;
    let mut builder = VorbisEncoderBuilder::new_with_serial(freq, channels, Vec::new(), 1);
    builder.bitrate_management_strategy(VorbisBitrateManagementStrategy::QualityVbr { target_quality: VORBIS_QUALITY });
    let mut encoder = builder.build().map_err(|e| AudioError::Encode(e.to_string()))?;

    let mut chunk_f32 = Vec::with_capacity(samples.len().min(4096));
    for block in samples.chunks(4096) {
        chunk_f32.clear();
        chunk_f32.extend(block.iter().map(|&s| f32::from(s) / 32768.0));
        encoder.encode_audio_block([&chunk_f32]).map_err(|e| AudioError::Encode(e.to_string()))?;
    }
    encoder.finish().map_err(|e| AudioError::Encode(e.to_string()))
}

/// Encode as wav / flac / opus / vorbis.
pub fn encode(samples: &[i16], sample_rate: u32, fmt: &str) -> Result<Vec<u8>, AudioError> {
    match fmt {
        "wav" => Ok(encode_wav(samples, sample_rate)),
        "flac" => encode_flac(samples, sample_rate),
        "opus" => encode_opus(samples, sample_rate),
        "vorbis" => encode_vorbis(samples, sample_rate),
        _ => Err(AudioError::Encode(format!("audio format must be one of {}, not '{fmt}'", FORMATS.join(", ")))),
    }
}

/// Mono samples in [-1, 1] from a FLAC file (stereo is averaged), with its sample rate.
pub fn decode_flac(data: &[u8]) -> Result<(Vec<f32>, u32), AudioError> {
    let mut reader = claxon::FlacReader::new(Cursor::new(data)).map_err(|e| AudioError::Encode(e.to_string()))?;
    let info = reader.streaminfo();
    if info.channels == 0 || info.bits_per_sample == 0 || info.bits_per_sample > 32 {
        return Err(AudioError::Encode("unsupported FLAC stream parameters".into()));
    }
    let scale = 1.0 / (1u64 << (info.bits_per_sample - 1)) as f64;
    let cap = info.samples.unwrap_or(0).min(data.len() as u64 * 4).min(4_000_000) as usize;
    let mut out = Vec::with_capacity(cap);
    let mut blocks = reader.blocks();
    let mut buf = Vec::new();
    while let Some(block) = blocks.read_next_or_eof(buf).map_err(|e| AudioError::Encode(e.to_string()))? {
        let n = block.duration() as usize;
        let chs = block.channels();
        if chs == 1 {
            out.extend(block.channel(0)[..n].iter().map(|&s| (f64::from(s) * scale) as f32));
        } else {
            let inv = scale / f64::from(chs);
            for i in 0..n {
                let sum: f64 = (0..chs).map(|c| f64::from(block.channel(c)[i])).sum();
                out.push((sum * inv) as f32);
            }
        }
        buf = block.into_buffer();
    }
    Ok((out, info.sample_rate))
}

/// Floats in [-1, 1] as 16-bit samples, clipped, scaled the way libsndfile does it.
///
/// libsndfile's FLAC PCM_16 writer (the path Python's `store.save_chunk` and `voices._roll_call`
/// use) scales float32 by 32768.0, rounds ties to even, and clips to [-32768, 32767] (NaN -> 0),
/// making `decode_flac` (`/ 32768.0`) -> `to_i16` an exact lossless round trip for every `i16`.
pub fn to_i16(samples: &[f32]) -> Vec<i16> {
    samples
        .iter()
        .map(
            |&x| {
                if x.is_nan() { 0 } else { (f64::from(x) * 32768.0).round_ties_even().clamp(-32768.0, 32767.0) as i16 }
            },
        )
        .collect()
}

fn percentile_linear(vals: &[f64], q: f64) -> f64 {
    let mut sorted = vals.to_vec();
    sorted.sort_by(f64::total_cmp);
    let pos = (q / 100.0) * (sorted.len() - 1) as f64;
    let lo = pos.floor() as usize;
    let hi = pos.ceil() as usize;
    sorted[lo] + (pos - lo as f64) * (sorted[hi] - sorted[lo])
}

/// (speech flag per frame, samples per frame). A frame is speech when it is 12 dB over the
/// recording's noise floor, or louder than -55 dBFS whatever the floor: the threshold only errs
/// towards keeping audio. Quiet speech in a very clean recording (a second voice at -65 dBFS over
/// a -95 dBFS floor) counts.
fn speech_frames(samples: &[i16], sample_rate: u32) -> (Vec<bool>, usize) {
    let n = ((f64::from(sample_rate) * FRAME_S) as usize).max(1);
    let count = samples.len() / n;
    if count == 0 {
        return (Vec::new(), n);
    }
    let full_scale_db = 20.0 * 32768.0_f64.log10();
    let db: Vec<f64> = (0..count)
        .map(|i| {
            let frame = &samples[i * n..(i + 1) * n];
            let mean_sq = frame.iter().map(|&s| f64::from(s) * f64::from(s)).sum::<f64>() / n as f64;
            10.0 * (mean_sq + 1e-9).log10() - full_scale_db
        })
        .collect();
    // Digital zeros (the first moments after the mic opens) aren't the noise floor.
    let real: Vec<f64> = db.iter().copied().filter(|&v| v > -150.0).collect();
    if real.is_empty() {
        return (vec![false; count], n);
    }
    let threshold = (percentile_linear(&real, 10.0) + 12.0).min(-55.0);
    let mut loud: Vec<bool> = db.iter().map(|&v| v > threshold).collect();
    // Drop short bursts (the hotkey's click, a bump): they aren't speech.
    let min_run = ((MIN_SPEECH_S / FRAME_S).round_ties_even() as usize).max(1);
    let mut i = 0;
    while i < count {
        if loud[i] {
            let start = i;
            while i < count && loud[i] {
                i += 1;
            }
            if i - start < min_run {
                loud[start..i].fill(false);
            }
        } else {
            i += 1;
        }
    }
    (loud, n)
}

/// Cut silence before and after the speech and shorten long pauses. Returns the input unchanged
/// when no speech is found, so a quiet recording is never emptied.
pub fn trim_silence(samples: &[i16], sample_rate: u32) -> Vec<i16> {
    let (speech, n) = speech_frames(samples, sample_rate);
    let idx: Vec<usize> = speech.iter().enumerate().filter_map(|(i, &s)| s.then_some(i)).collect();
    if idx.is_empty() {
        return samples.to_vec();
    }
    let p = (PAD_S / FRAME_S).round_ties_even() as usize;
    let count = speech.len();
    let mut keep = vec![false; count];
    let first = idx[0].saturating_sub(p);
    let last = (idx[idx.len() - 1] + p + 1).min(count);
    keep[first..last].fill(true);

    let half = (MAX_PAUSE_S / 2.0 / FRAME_S).round_ties_even() as usize;
    for pair in idx.windows(2) {
        let (a, b) = (pair[0], pair[1]);
        if ((b - a - 1) as f64) * FRAME_S > MAX_PAUSE_S {
            let cut_start = a + 1 + half;
            let cut_end = b - half;
            if cut_start < cut_end {
                keep[cut_start..cut_end].fill(false);
            }
        }
    }

    let mut out = Vec::with_capacity(samples.len());
    for (i, &k) in keep.iter().enumerate() {
        if k {
            out.extend_from_slice(&samples[i * n..(i + 1) * n]);
        }
    }
    // Keep or drop the trailing partial frame with the last full frame.
    if keep[count - 1] {
        out.extend_from_slice(&samples[count * n..]);
    }
    out
}

pub struct Prepared {
    pub data: Vec<u8>,
    /// The API's name for the format.
    pub format: &'static str,
    /// Seconds of audio in it.
    pub seconds: f64,
}

/// Audio to upload from a recorded WAV. Callers fall back to the original on any error.
pub fn prepare(wav: &[u8], fmt: &str, trim: bool) -> Result<Prepared, AudioError> {
    let (mut samples, rate) = decode_wav(wav)?;
    if fmt == "wav" && !trim {
        return Ok(Prepared { data: wav.to_vec(), format: "wav", seconds: samples.len() as f64 / f64::from(rate) });
    }
    if trim {
        samples = trim_silence(&samples, rate);
    }
    let data = encode(&samples, rate, fmt)?;
    Ok(Prepared { data, format: api_format(fmt), seconds: samples.len() as f64 / f64::from(rate) })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f64::consts::PI;

    const RATE: u32 = 16_000;

    fn noise(seconds: f64, level: f64) -> Vec<i16> {
        // Deterministic Box-Muller Gaussian noise matching the Python test helper's amplitude.
        let n = (f64::from(RATE) * seconds) as usize;
        let mut s = 0x9e37_79b9_7f4a_7c15u64;
        let mut next_u = || {
            s = s.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut z = s;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            z ^= z >> 31;
            ((z >> 11) as f64 + 0.5) / ((1u64 << 53) as f64)
        };
        let mut out = Vec::with_capacity(n);
        while out.len() < n {
            let u1 = next_u().max(1e-12);
            let u2 = next_u();
            let r = (-2.0 * u1.ln()).sqrt() * level;
            let theta = 2.0 * PI * u2;
            out.push((r * theta.cos()).clamp(-32768.0, 32767.0) as i16);
            if out.len() < n {
                out.push((r * theta.sin()).clamp(-32768.0, 32767.0) as i16);
            }
        }
        out
    }

    fn tone(seconds: f64, amp: f64) -> Vec<i16> {
        let n = (f64::from(RATE) * seconds) as usize;
        (0..n).map(|i| (amp * (2.0 * PI * 220.0 * i as f64 / f64::from(RATE)).sin()) as i16).collect()
    }

    fn clip(parts: &[Vec<i16>]) -> Vec<i16> {
        parts.iter().flat_map(|p| p.iter().copied()).collect()
    }

    fn secs(x: &[i16]) -> f64 {
        x.len() as f64 / f64::from(RATE)
    }

    fn assert_approx(actual: f64, expected: f64, tol: f64) {
        assert!((actual - expected).abs() <= tol, "expected {expected} ± {tol}, got {actual}");
    }

    fn make_chunk(tag: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(8 + body.len() + (body.len() & 1));
        out.extend_from_slice(tag);
        out.extend_from_slice(&(body.len() as u32).to_le_bytes());
        out.extend_from_slice(body);
        if body.len() % 2 == 1 {
            out.push(0);
        }
        out
    }

    #[test]
    fn trim_cuts_edges_and_shortens_long_pauses() {
        let x = clip(&[noise(1.5, 30.0), tone(1.0, 8000.0), noise(3.0, 30.0), tone(1.0, 8000.0), noise(2.0, 30.0)]);
        let y = trim_silence(&x, RATE);
        // 0.3 pad + 1 speech + 1.0 pause + 1 speech + 0.3 pad
        assert_approx(secs(&y), 3.6, 0.1);
        let uploaded = prepare(&encode_wav(&x, RATE), "flac", true).unwrap();
        let (samples, _) = decode_flac(&uploaded.data).unwrap();
        assert_eq!((to_i16(&samples), uploaded.format), (y, "flac"));
    }

    #[test]
    fn short_pauses_are_kept() {
        let x = clip(&[noise(0.3, 30.0), tone(1.0, 8000.0), noise(0.8, 30.0), tone(1.0, 8000.0), noise(0.3, 30.0)]);
        assert_approx(secs(&trim_silence(&x, RATE)), secs(&x), 0.05);
    }

    #[test]
    fn quiet_speech_in_clean_recording_is_kept() {
        // Second voice far below -55 dBFS but well above a very low noise floor (-65 over -95 dBFS).
        let x = clip(&[
            noise(1.0, 1.0),
            tone(1.0, 8000.0),
            noise(4.0, 1.0),
            tone(1.0, 20.0),
            noise(4.0, 1.0),
            tone(1.0, 8000.0),
        ]);
        assert_approx(secs(&trim_silence(&x, RATE)), 5.3, 0.1);
    }

    #[test]
    fn digital_silence_at_start_is_not_noise_floor() {
        let x = clip(&[vec![0i16; RATE as usize], noise(1.0, 30.0), tone(1.0, 8000.0), noise(1.0, 30.0)]);
        assert_approx(secs(&trim_silence(&x, RATE)), 1.6, 0.1);
    }

    #[test]
    fn key_click_at_end_is_not_speech() {
        let x = clip(&[noise(1.0, 30.0), tone(1.0, 8000.0), noise(2.0, 30.0), tone(0.03, 8000.0), noise(0.5, 30.0)]);
        assert_approx(secs(&trim_silence(&x, RATE)), 1.6, 0.1);
    }

    #[test]
    fn no_speech_and_full_scale_extremes() {
        let x = noise(2.0, 30.0);
        assert_eq!(trim_silence(&x, RATE), x);
        assert!(trim_silence(&[], RATE).is_empty());
        // Shorter than a single 20 ms frame (320 samples at 16 kHz): returned unchanged.
        let subframe = vec![8000i16; 10];
        assert_eq!(trim_silence(&subframe, RATE), subframe);
        // Pure digital silence (all zeros): no real noise floor, returned unchanged.
        let zeros = vec![0i16; RATE as usize];
        assert_eq!(trim_silence(&zeros, RATE), zeros);
        // Full-scale i16::MIN must not overflow when squared.
        let extreme = clip(&[noise(1.0, 30.0), vec![i16::MIN; RATE as usize], noise(1.0, 30.0)]);
        assert_approx(secs(&trim_silence(&extreme, RATE)), 1.6, 0.1);
    }

    #[test]
    fn decode_wav_accepts_extra_chunks_and_wrong_data_size() {
        let samples = vec![100i16, -200, 300, i16::MIN, i16::MAX];
        let mut fmt = Vec::new();
        fmt.extend_from_slice(&1u16.to_le_bytes()); // PCM
        fmt.extend_from_slice(&1u16.to_le_bytes()); // mono
        fmt.extend_from_slice(&RATE.to_le_bytes());
        fmt.extend_from_slice(&(RATE * 2).to_le_bytes());
        fmt.extend_from_slice(&2u16.to_le_bytes());
        fmt.extend_from_slice(&16u16.to_le_bytes());
        let pcm: Vec<u8> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();

        // Extra odd-sized JUNK before fmt and odd-sized LIST before data.
        let mut body = b"WAVE".to_vec();
        body.extend(make_chunk(b"JUNK", b"abc"));
        body.extend(make_chunk(b"fmt ", &fmt));
        body.extend(make_chunk(b"LIST", b"12345"));
        body.extend(make_chunk(b"data", &pcm));
        let mut wav = b"RIFF".to_vec();
        wav.extend_from_slice(&(body.len() as u32).to_le_bytes());
        wav.extend(&body);
        assert_eq!(decode_wav(&wav).unwrap(), (samples.clone(), RATE));

        // Data chunk whose declared size is far larger than the remaining bytes (streaming WAV).
        let mut body_big = b"WAVE".to_vec();
        body_big.extend(make_chunk(b"fmt ", &fmt));
        body_big.extend_from_slice(b"data");
        body_big.extend_from_slice(&u32::MAX.to_le_bytes());
        body_big.extend_from_slice(&pcm);
        let mut wav_big = b"RIFF".to_vec();
        wav_big.extend_from_slice(&(body_big.len() as u32).to_le_bytes());
        wav_big.extend(&body_big);
        assert_eq!(decode_wav(&wav_big).unwrap(), (samples.clone(), RATE));

        // Data chunk whose declared size is smaller (odd 5 -> 2 frames = 4 bytes).
        let mut body_small = b"WAVE".to_vec();
        body_small.extend(make_chunk(b"fmt ", &fmt));
        body_small.extend_from_slice(b"data");
        body_small.extend_from_slice(&5u32.to_le_bytes());
        body_small.extend_from_slice(&pcm);
        let mut wav_small = b"RIFF".to_vec();
        wav_small.extend_from_slice(&(body_small.len() as u32).to_le_bytes());
        wav_small.extend(&body_small);
        assert_eq!(decode_wav(&wav_small).unwrap(), (vec![100, -200], RATE));

        // WAVE_FORMAT_EXTENSIBLE with PCM subformat.
        let mut fmt_ext = fmt.clone();
        fmt_ext[0..2].copy_from_slice(&WAVE_FORMAT_EXTENSIBLE.to_le_bytes());
        fmt_ext.extend_from_slice(&22u16.to_le_bytes()); // cbSize
        fmt_ext.extend_from_slice(&16u16.to_le_bytes()); // valid bits
        fmt_ext.extend_from_slice(&4u32.to_le_bytes()); // channel mask
        fmt_ext.extend_from_slice(&KSDATAFORMAT_SUBTYPE_PCM);
        let mut body_ext = b"WAVE".to_vec();
        body_ext.extend(make_chunk(b"fmt ", &fmt_ext));
        body_ext.extend(make_chunk(b"data", &pcm));
        let mut wav_ext = b"RIFF".to_vec();
        wav_ext.extend_from_slice(&(body_ext.len() as u32).to_le_bytes());
        wav_ext.extend(&body_ext);
        assert_eq!(decode_wav(&wav_ext).unwrap(), (samples, RATE));
    }

    #[test]
    fn decode_wav_rejects_non_recordings() {
        assert!(matches!(decode_wav(b"not a wav"), Err(AudioError::NotARecording(_))));
        assert!(matches!(decode_wav(b"RIFF\x04\x00\x00\x00WAVE"), Err(AudioError::NotARecording(_))));

        // Stereo WAV must be rejected as NotARecording.
        let mut stereo = encode_wav(&[0i16; 100], 44_100);
        stereo[22..24].copy_from_slice(&2u16.to_le_bytes());
        assert!(matches!(decode_wav(&stereo), Err(AudioError::NotARecording(_))));

        // `data` chunk before `fmt ` chunk.
        let mut fmt = Vec::new();
        fmt.extend_from_slice(&WAVE_FORMAT_PCM.to_le_bytes());
        fmt.extend_from_slice(&1u16.to_le_bytes());
        fmt.extend_from_slice(&RATE.to_le_bytes());
        fmt.extend_from_slice(&(RATE * 2).to_le_bytes());
        fmt.extend_from_slice(&2u16.to_le_bytes());
        fmt.extend_from_slice(&16u16.to_le_bytes());
        let mut body = b"WAVE".to_vec();
        body.extend(make_chunk(b"data", &[0, 0, 1, 0]));
        body.extend(make_chunk(b"fmt ", &fmt));
        let mut data_first = b"RIFF".to_vec();
        data_first.extend_from_slice(&(body.len() as u32).to_le_bytes());
        data_first.extend(&body);
        assert_eq!(decode_wav(&data_first), Err(AudioError::NotARecording("data chunk before fmt chunk".into())));

        // Zero sample rate.
        let zero_rate = encode_wav(&[1, 2, 3], 0);
        assert_eq!(decode_wav(&zero_rate), Err(AudioError::NotARecording("bad sample rate".into())));

        // 32-bit IEEE float WAV (format tag 3).
        let mut float_fmt = Vec::new();
        float_fmt.extend_from_slice(&3u16.to_le_bytes()); // WAVE_FORMAT_IEEE_FLOAT
        float_fmt.extend_from_slice(&1u16.to_le_bytes());
        float_fmt.extend_from_slice(&RATE.to_le_bytes());
        float_fmt.extend_from_slice(&(RATE * 4).to_le_bytes());
        float_fmt.extend_from_slice(&4u16.to_le_bytes());
        float_fmt.extend_from_slice(&32u16.to_le_bytes());
        let mut float_body = b"WAVE".to_vec();
        float_body.extend(make_chunk(b"fmt ", &float_fmt));
        float_body.extend(make_chunk(b"data", &[0; 16]));
        let mut float_wav = b"RIFF".to_vec();
        float_wav.extend_from_slice(&(float_body.len() as u32).to_le_bytes());
        float_wav.extend(&float_body);
        assert_eq!(decode_wav(&float_wav), Err(AudioError::NotARecording("unknown format: 3".into())));
    }

    #[test]
    fn flac_round_trip_is_lossless_including_extremes_and_short_clips() {
        let cases: Vec<(&str, Vec<i16>)> = vec![
            ("empty", vec![]),
            ("one", vec![12345]),
            ("fifteen", (0..15).map(|i| i * 1000 - 7000).collect()),
            ("silence", vec![0i16; 8000]),
            ("full_scale_min", vec![i16::MIN; 5000]),
            ("alternating_extremes", (0..4097).map(|i| if i % 2 == 0 { i16::MIN } else { i16::MAX }).collect()),
            ("noise_and_tone", clip(&[noise(1.0, 30.0), tone(2.0, 8000.0), noise(1.0, 30.0)])),
        ];
        for (name, x) in cases {
            let wav = encode_wav(&x, RATE);
            let p = prepare(&wav, "flac", false).unwrap_or_else(|e| panic!("{name}: {e}"));
            assert_eq!(p.format, "flac");
            assert_eq!(&p.data[..4], b"fLaC");
            assert_approx(p.seconds, secs(&x), 1e-9);
            if x.len() >= 16000 {
                assert!(p.data.len() < wav.len(), "{name} should compress smaller than WAV");
            }
            let mut reader = claxon::FlacReader::new(Cursor::new(&p.data)).unwrap();
            assert_eq!(reader.streaminfo().sample_rate, RATE);
            assert_eq!(reader.streaminfo().channels, 1);
            assert_eq!(reader.streaminfo().bits_per_sample, 16);
            let back: Vec<i16> = reader.samples().map(|s| s.unwrap() as i16).collect();
            assert_eq!(back, x, "lossless round-trip failed for {name}");

            // Also verify decode_flac -> to_i16 round-trips losslessly.
            let (f32_back, rate) = decode_flac(&p.data).unwrap();
            assert_eq!(rate, RATE);
            assert_eq!(to_i16(&f32_back), x, "decode_flac/to_i16 round-trip failed for {name}");
        }
    }

    #[test]
    fn opus_and_vorbis_compress_and_handle_short_and_odd_lengths() {
        let long = clip(&[noise(1.0, 30.0), tone(2.0, 8000.0), noise(1.0, 30.0)]);
        let wav = encode_wav(&long, RATE);

        let opus = prepare(&wav, "opus", false).unwrap();
        assert_eq!(opus.format, "ogg");
        assert_eq!(&opus.data[..4], b"OggS");
        assert!(opus.data.len() < wav.len() / 5, "opus {} vs wav {}", opus.data.len(), wav.len());

        let vorbis = prepare(&wav, "vorbis", false).unwrap();
        assert_eq!(vorbis.format, "ogg");
        assert_eq!(&vorbis.data[..4], b"OggS");
        assert!(vorbis.data.len() < wav.len() / 5, "vorbis {} vs wav {}", vorbis.data.len(), wav.len());

        // Short and non-frame-multiple clips must all encode cleanly.
        for len in [0usize, 1, 7, 319, 320, 321, 500, 1600] {
            let x: Vec<i16> = (0..len).map(|i| ((i as f64 * 0.1).sin() * 5000.0) as i16).collect();
            let o = encode(&x, RATE, "opus").unwrap_or_else(|e| panic!("opus len={len}: {e}"));
            assert_eq!(&o[..4], b"OggS");
            let v = encode(&x, RATE, "vorbis").unwrap_or_else(|e| panic!("vorbis len={len}: {e}"));
            assert_eq!(&v[..4], b"OggS");
        }
    }

    #[test]
    fn plain_wav_passes_through_untouched_and_unknown_format_errors() {
        let wav = encode_wav(&tone(1.0, 8000.0), RATE);
        let p = prepare(&wav, "wav", false).unwrap();
        assert_eq!(p.data, wav);
        assert_eq!(p.format, "wav");
        assert_approx(p.seconds, 1.0, 1e-9);

        let err = encode(&[0i16; 10], RATE, "mp3").unwrap_err();
        assert_eq!(err.to_string(), "audio format must be one of wav, flac, opus, vorbis, not 'mp3'");
    }

    #[test]
    fn to_i16_matches_libsndfile_flac_scaling_and_handles_edges() {
        // Every i16 value round-trips through x / 32768.0 -> to_i16.
        let all: Vec<i16> = (i16::MIN..=i16::MAX).collect();
        let floats: Vec<f32> = all.iter().map(|&s| f32::from(s) / 32768.0).collect();
        assert_eq!(to_i16(&floats), all);

        let special = [
            -1.5,
            -1.0,
            -0.5,
            0.0,
            0.5,
            1.0,
            1.5,
            16383.5 / 32768.0, // ties to even -> 16384
            16384.5 / 32768.0, // ties to even -> 16384
            16385.5 / 32768.0, // ties to even -> 16386
            f32::NAN,
            f32::INFINITY,
            f32::NEG_INFINITY,
        ];
        assert_eq!(
            to_i16(&special),
            vec![-32768, -32768, -16384, 0, 16384, 32767, 32767, 16384, 16384, 16386, 0, 32767, -32768]
        );
    }

    #[test]
    fn decode_flac_averages_stereo() {
        use flacenc::bitsink::ByteSink;
        use flacenc::component::BitRepr;
        use flacenc::config::Encoder;
        use flacenc::error::Verify;
        use flacenc::source::MemSource;

        // Interleaved stereo: (16384, 0) -> avg 8192 -> 0.25; (-32768, 0) -> -0.5.
        let stereo = vec![16384i32, 0, -32768, 0, 16384, 16384];
        let mut cfg = Encoder::default();
        cfg.multithread = false;
        let config = cfg.into_verified().unwrap();
        let src = MemSource::from_samples(&stereo, 2, 16, RATE as usize);
        let mut stream = flacenc::encode_with_fixed_block_size(&config, src, config.block_size).unwrap();
        stream.stream_info_mut().set_block_sizes(config.block_size, config.block_size).unwrap();
        let mut sink = ByteSink::new();
        stream.write(&mut sink).unwrap();
        let (mono, rate) = decode_flac(sink.as_slice()).unwrap();
        assert_eq!(rate, RATE);
        assert_eq!(mono, vec![0.25, -0.5, 0.5]);
    }

    #[test]
    fn opus_ogg_headers_and_granule_positions_match_input_length() {
        for rate in [8_000u32, 16_000, 48_000] {
            let scale48 = u64::from(48_000 / rate);
            for len in [0usize, 1, 7, 319, 320, 321, 500, 1600, 4097] {
                let x: Vec<i16> = (0..len).map(|i| ((i as f64 * 0.1).sin() * 8000.0) as i16).collect();
                let data = encode(&x, rate, "opus").unwrap();
                let mut rdr = ogg::PacketReader::new(Cursor::new(&data));
                let head = rdr.read_packet_expected().unwrap();
                assert_eq!(&head.data[..8], b"OpusHead");
                assert_eq!(head.data[8], 1);
                assert_eq!(head.data[9], 1);
                let pre_skip = u16::from_le_bytes([head.data[10], head.data[11]]) as u64;
                assert!(pre_skip > 0, "expected encoder lookahead pre-skip");
                assert_eq!(u32::from_le_bytes(head.data[12..16].try_into().unwrap()), rate);

                let tags = rdr.read_packet_expected().unwrap();
                assert_eq!(&tags.data[..8], b"OpusTags");

                let mut last_gp = 0u64;
                let mut audio_packets = 0usize;
                while let Some(pkt) = rdr.read_packet().unwrap() {
                    audio_packets += 1;
                    last_gp = pkt.absgp_page();
                }
                assert!(audio_packets >= 1);
                assert_eq!(last_gp - pre_skip, len as u64 * scale48, "rate={rate} len={len}: final granule mismatch");
            }
        }
        assert!(encode(&[0i16; 100], 44_100, "opus").is_err());
    }

    struct OpusDecoderGuard(*mut unsafe_libopus::OpusDecoder);

    impl Drop for OpusDecoderGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe { unsafe_libopus::opus_decoder_destroy(self.0) };
            }
        }
    }

    #[test]
    fn opus_round_trips_through_decoder() {
        use unsafe_libopus::{OPUS_OK, opus_decode, opus_decoder_create};

        for (rate, len) in [(RATE, RATE as usize), (RATE, RATE as usize + 137), (48_000, 24_000 + 53)] {
            let x: Vec<i16> =
                (0..len).map(|i| (12000.0 * (2.0 * PI * 220.0 * i as f64 / f64::from(rate)).sin()) as i16).collect();
            let data = encode(&x, rate, "opus").unwrap();
            let mut rdr = ogg::PacketReader::new(Cursor::new(&data));
            let head = rdr.read_packet_expected().unwrap();
            assert_eq!(&head.data[..8], b"OpusHead");
            let pre_skip_48k = u16::from_le_bytes([head.data[10], head.data[11]]) as usize;
            let input_rate = u32::from_le_bytes(head.data[12..16].try_into().unwrap());
            assert_eq!(input_rate, rate);
            let tags = rdr.read_packet_expected().unwrap();
            assert_eq!(&tags.data[..8], b"OpusTags");

            let mut err = 0i32;
            let raw_dec = unsafe { opus_decoder_create(rate as i32, 1, &mut err) };
            assert_eq!(err, OPUS_OK);
            assert!(!raw_dec.is_null());
            let dec = OpusDecoderGuard(raw_dec);

            let max_frame = (rate as usize * 120) / 1000; // 120 ms max Opus packet
            let mut frame = vec![0i16; max_frame];
            let mut pcm = Vec::new();
            let mut last_gp = 0u64;
            while let Some(pkt) = rdr.read_packet().unwrap() {
                last_gp = pkt.absgp_page();
                let n = unsafe {
                    opus_decode(
                        dec.0,
                        pkt.data.as_ptr(),
                        pkt.data.len() as i32,
                        frame.as_mut_ptr(),
                        max_frame as i32,
                        0,
                    )
                };
                assert!(n > 0, "opus_decode failed: {n}");
                pcm.extend_from_slice(&frame[..n as usize]);
            }

            let scale48 = (48_000 / rate) as usize;
            let pre_skip = pre_skip_48k / scale48;
            let expected_len = (last_gp as usize - pre_skip_48k) / scale48;
            assert!(pcm.len() >= pre_skip + expected_len);
            let decoded = &pcm[pre_skip..pre_skip + expected_len];
            assert_eq!(decoded.len(), x.len(), "rate={rate} len={len}");

            let skip = (rate as usize / 50).min(x.len() / 4);
            let a = &x[skip..];
            let b = &decoded[skip..];
            let dot: f64 = a.iter().zip(b).map(|(&u, &v)| f64::from(u) * f64::from(v)).sum();
            let norm_a: f64 = a.iter().map(|&u| f64::from(u) * f64::from(u)).sum::<f64>().sqrt();
            let norm_b: f64 = b.iter().map(|&v| f64::from(v) * f64::from(v)).sum::<f64>().sqrt();
            let corr = dot / (norm_a * norm_b);
            assert!(corr > 0.9, "rate={rate} len={len}: weak correlation {corr:.4}");
        }
    }

    #[test]
    fn vorbis_round_trips_through_decoder() {
        let x = tone(1.0, 12000.0);
        let data = encode(&x, RATE, "vorbis").unwrap();
        let mut dec = vorbis_rs::VorbisDecoder::new(Cursor::new(&data)).unwrap();
        assert_eq!(dec.sampling_frequency().get(), RATE);
        assert_eq!(dec.channels().get(), 1);
        let mut out = Vec::new();
        while let Some(block) = dec.decode_audio_block().unwrap() {
            out.extend_from_slice(block.samples()[0]);
        }
        assert_eq!(out.len(), x.len());
    }

    #[test]
    fn reads_wav_and_flac_written_by_python_and_rejects_bad_flac() {
        let samples = [-32768i16, -16384, -1, 0, 1, 16384, 32767, 1234, -5678, 42];
        // Bytes written by Python's audio.encode_wav(samples, 16000).
        let py_wav: &[u8] = &[
            82, 73, 70, 70, 56, 0, 0, 0, 87, 65, 86, 69, 102, 109, 116, 32, 16, 0, 0, 0, 1, 0, 1, 0, 128, 62, 0, 0, 0,
            125, 0, 0, 2, 0, 16, 0, 100, 97, 116, 97, 20, 0, 0, 0, 0, 128, 0, 192, 255, 255, 0, 0, 1, 0, 0, 64, 255,
            127, 210, 4, 210, 233, 42, 0,
        ];
        // Bytes written by Python's audio.encode(samples, 16000, "flac") (libsndfile / libFLAC).
        let py_flac: &[u8] = &[
            102, 76, 97, 67, 0, 0, 0, 34, 16, 0, 16, 0, 0, 0, 30, 0, 0, 30, 3, 232, 0, 240, 0, 0, 0, 10, 57, 93, 36,
            82, 139, 254, 7, 232, 191, 102, 12, 213, 234, 247, 160, 213, 132, 0, 0, 40, 32, 0, 0, 0, 114, 101, 102,
            101, 114, 101, 110, 99, 101, 32, 108, 105, 98, 70, 76, 65, 67, 32, 49, 46, 52, 46, 51, 32, 50, 48, 50, 51,
            48, 54, 50, 51, 0, 0, 0, 0, 255, 248, 101, 8, 0, 9, 202, 2, 128, 0, 192, 0, 255, 255, 0, 0, 0, 1, 64, 0,
            127, 255, 4, 210, 233, 210, 0, 42, 250, 29,
        ];

        assert_eq!(encode_wav(&samples, RATE), py_wav);
        assert_eq!(decode_wav(py_wav).unwrap(), (samples.to_vec(), RATE));

        let (f32s, rate) = decode_flac(py_flac).unwrap();
        assert_eq!(rate, RATE);
        assert_eq!(f32s, samples.iter().map(|&s| f32::from(s) / 32768.0).collect::<Vec<_>>());
        assert_eq!(to_i16(&f32s), samples);
        assert!(decode_flac(b"not flac").is_err());
    }
}
