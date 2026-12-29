//! Audio helpers: base64 encode, MP3 -> PCM16 mono (Symphonia),
//! linear resampling. The core wants base64 PCM16 mono LE at 16/24/48 kHz;
//! this plugin always returns 24 kHz.

use std::io::Cursor;

pub const RATE: u32 = 24_000;

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

pub fn b64_encode(data: &[u8]) -> String {
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b = [
            chunk[0] as u32,
            *chunk.get(1).unwrap_or(&0) as u32,
            *chunk.get(2).unwrap_or(&0) as u32,
        ];
        let n = (b[0] << 16) | (b[1] << 8) | b[2];
        out.push(B64[(n >> 18) as usize & 63] as char);
        out.push(B64[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            B64[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            B64[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

/// Decode an MP3 stream to PCM16 mono LE at 24 kHz.
pub fn mp3_to_pcm24(mp3: &[u8]) -> Result<Vec<u8>, String> {
    use symphonia::core::audio::SampleBuffer;
    use symphonia::core::codecs::DecoderOptions;
    use symphonia::core::errors::Error;
    use symphonia::core::formats::FormatOptions;
    use symphonia::core::io::MediaSourceStream;
    use symphonia::core::meta::MetadataOptions;
    use symphonia::core::probe::Hint;

    let mss = MediaSourceStream::new(
        Box::new(Cursor::new(mp3.to_vec())),
        Default::default(),
    );
    let mut hint = Hint::new();
    hint.with_extension("mp3");
    let probed = symphonia::default::get_probe()
        .format(
            &hint,
            mss,
            &FormatOptions::default(),
            &MetadataOptions::default(),
        )
        .map_err(|e| format!("не удалось разобрать MP3 от Edge: {e}"))?;
    let mut format = probed.format;
    let track = format
        .default_track()
        .ok_or("в MP3 от Edge нет аудиодорожки")?;
    let track_id = track.id;
    let mut decoder = symphonia::default::get_codecs()
        .make(&track.codec_params, &DecoderOptions::default())
        .map_err(|e| format!("нет декодера MP3: {e}"))?;

    let mut mono: Vec<i16> = Vec::new();
    let mut src_rate = RATE;
    let mut sample_buf: Option<SampleBuffer<i16>> = None;
    loop {
        let packet = match format.next_packet() {
            Ok(p) => p,
            Err(Error::IoError(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
            Err(_) => break,
        };
        if packet.track_id() != track_id {
            continue;
        }
        match decoder.decode(&packet) {
            Ok(audio_buf) => {
                let spec = *audio_buf.spec();
                src_rate = spec.rate;
                let channels = spec.channels.count().max(1);
                if sample_buf.is_none() {
                    sample_buf = Some(SampleBuffer::<i16>::new(
                        audio_buf.capacity() as u64,
                        spec,
                    ));
                }
                if let Some(buf) = &mut sample_buf {
                    buf.copy_interleaved_ref(audio_buf);
                    for frame in buf.samples().chunks(channels) {
                        let sum: i32 = frame.iter().map(|s| *s as i32).sum();
                        mono.push((sum / frame.len() as i32) as i16);
                    }
                }
            }
            Err(Error::DecodeError(_)) => continue,
            Err(_) => break,
        }
    }
    if mono.is_empty() {
        return Err("Edge вернул пустое аудио".into());
    }
    let mono = resample(&mono, src_rate, RATE);
    Ok(pcm_bytes(&trim_silence(&mono)))
}

pub fn resample(samples: &[i16], from: u32, to: u32) -> Vec<i16> {
    if from == to || samples.is_empty() {
        return samples.to_vec();
    }
    let out_len = (samples.len() as u64 * to as u64 / from as u64) as usize;
    let mut out = Vec::with_capacity(out_len);
    for i in 0..out_len {
        let pos = i as f64 * from as f64 / to as f64;
        let idx = pos.floor() as usize;
        let frac = pos - idx as f64;
        let a = samples[idx.min(samples.len() - 1)] as f64;
        let b = samples[(idx + 1).min(samples.len() - 1)] as f64;
        out.push((a + (b - a) * frac).round() as i16);
    }
    out
}

/// Trim exact-zero head/tail (MP3 encoder delay/padding), keep a small pad.
pub fn trim_silence(samples: &[i16]) -> Vec<i16> {
    let first = samples.iter().position(|s| *s != 0).unwrap_or(0);
    let last = samples
        .iter()
        .rposition(|s| *s != 0)
        .unwrap_or(samples.len().saturating_sub(1));
    let pad = (RATE as usize) / 50; // 20 ms
    let start = first.saturating_sub(pad);
    let end = (last + 1 + pad).min(samples.len());
    if start >= end {
        return samples.to_vec();
    }
    samples[start..end].to_vec()
}

pub fn pcm_bytes(samples: &[i16]) -> Vec<u8> {
    let mut out = Vec::with_capacity(samples.len() * 2);
    for s in samples {
        out.extend_from_slice(&s.to_le_bytes());
    }
    out
}

/// (seconds, RMS 0..1, peak 0..1) of PCM16 mono at 24 kHz, for status text.
pub fn pcm_stats(pcm: &[u8]) -> (f64, f64, f64) {
    let n = pcm.len() / 2;
    if n == 0 {
        return (0.0, 0.0, 0.0);
    }
    let mut sum_sq = 0f64;
    let mut peak = 0f64;
    for i in 0..n {
        let v = i16::from_le_bytes([pcm[i * 2], pcm[i * 2 + 1]]) as f64 / 32768.0;
        sum_sq += v * v;
        peak = peak.max(v.abs());
    }
    (
        n as f64 / RATE as f64,
        (sum_sq / n as f64).sqrt(),
        peak,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn b64_encode_known() {
        assert_eq!(b64_encode(b""), "");
        assert_eq!(b64_encode(b"f"), "Zg==");
        assert_eq!(b64_encode(b"fo"), "Zm8=");
        assert_eq!(b64_encode(b"foo"), "Zm9v");
    }

    #[test]
    fn resample_halves() {
        let out = resample(&[0, 1000, 2000, 3000], 48000, 24000);
        assert_eq!(out.len(), 2);
        assert_eq!(out[0], 0);
    }

    #[test]
    fn decode_edge_sample_mp3() {
        // Real MP3 captured from the Edge read-aloud endpoint
        // (ru-RU-SvetlanaNeural, "Привет! Это проверка синтеза речи.").
        let mp3 = include_bytes!("../tests/fixtures/edge-sample.mp3");
        let pcm = mp3_to_pcm24(mp3).expect("decode sample");
        let (secs, rms, peak) = pcm_stats(&pcm);
        assert!(secs > 1.0 && secs < 10.0, "secs={secs}");
        assert!(rms > 0.01, "rms={rms}");
        assert!(peak > 0.1, "peak={peak}");
        assert_eq!(pcm.len() % 2, 0);
    }
}

pub fn b64_decode(s: &str) -> Result<Vec<u8>, String> {
    fn val(c: u8) -> Option<u32> {
        match c {
            b'A'..=b'Z' => Some((c - b'A') as u32),
            b'a'..=b'z' => Some((c - b'a' + 26) as u32),
            b'0'..=b'9' => Some((c - b'0' + 52) as u32),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    let bytes: Vec<u8> = s.bytes().filter(|c| !c.is_ascii_whitespace()).collect();
    if bytes.len() % 4 != 0 {
        return Err("некорректный base64 в ответе Google TTS".into());
    }
    let mut out = Vec::with_capacity(bytes.len() / 4 * 3);
    for chunk in bytes.chunks(4) {
        let pad = chunk.iter().filter(|&&c| c == b'=').count();
        let mut n: u32 = 0;
        for &c in chunk {
            n = (n << 6) | if c == b'=' { 0 } else { val(c).ok_or("некорректный base64 в ответе Google TTS")? };
        }
        out.push((n >> 16) as u8);
        if pad < 2 { out.push((n >> 8) as u8); }
        if pad < 1 { out.push(n as u8); }
    }
    Ok(out)
}

/// Google LINEAR16 returns a WAV container; extract the `data` chunk.
pub fn wav_to_pcm(wav: &[u8]) -> Vec<u8> {
    if wav.len() < 44 || &wav[0..4] != b"RIFF" || &wav[8..12] != b"WAVE" {
        return wav.to_vec();
    }
    let mut pos = 12usize;
    while pos + 8 <= wav.len() {
        let id = &wav[pos..pos + 4];
        let size = u32::from_le_bytes([wav[pos + 4], wav[pos + 5], wav[pos + 6], wav[pos + 7]]) as usize;
        let start = pos + 8;
        if id == b"data" {
            let end = (start + size).min(wav.len());
            let mut pcm = wav[start..end].to_vec();
            pcm.truncate(pcm.len() & !1);
            return pcm;
        }
        pos = start + size + (size & 1);
    }
    Vec::new()
}
