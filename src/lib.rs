//! Edge TTS provider for YaJarvis: Microsoft Edge neural voices
//! (Svetlana/Dmitry), free and without a key.
//! Returns PCM16 mono LE at 24 kHz.

pub mod audio;
pub mod drm;
pub mod edge;
pub mod text;

use std::time::{Duration, Instant};

#[derive(Clone, Debug)]
pub struct SynthSettings {
    /// Short Edge voice name, e.g. ru-RU-SvetlanaNeural.
    pub edge_voice: String,
    pub rate_pct: i32,
    pub pitch_hz: i32,
}

impl Default for SynthSettings {
    fn default() -> Self {
        SynthSettings {
            edge_voice: "ru-RU-SvetlanaNeural".into(),
            rate_pct: 0,
            pitch_hz: 0,
        }
    }
}

/// Synthesize `text` to PCM16 mono LE at 24 kHz.
///
/// `requested_voice` is the core's `voice` field: an Edge short name
/// (`ru-RU-DmitryNeural`) or empty to use the plugin settings. Long text is split into sentence chunks, each
/// synthesized separately and concatenated; `deadline` bounds the whole
/// call (the core waits 45 s for Rust `tts.speak`).
pub fn synthesize(
    settings: &SynthSettings,
    text: &str,
    requested_voice: &str,
    deadline: Instant,
) -> Result<Vec<u8>, String> {
    let chunks = text::chunk(text, 700);
    if chunks.is_empty() {
        return Err("пустой текст для озвучки".into());
    }
    let requested = requested_voice.trim();
    let mut pcm: Vec<u8> = Vec::new();
    let short = if requested.is_empty() {
        settings.edge_voice.as_str()
    } else {
        requested
    };
    let full = text::full_voice_name(short)
        .ok_or_else(|| format!("неизвестный голос Edge: {short}"))?;
    let mut client = edge::EdgeClient::new();
    for chunk in &chunks {
        if Instant::now() >= deadline {
            return Err("не хватило времени на синтез речи".into());
        }
        let mp3 = client.synth_mp3(
            chunk,
            &full,
            settings.rate_pct,
            settings.pitch_hz,
            deadline,
        )?;
        pcm.extend_from_slice(&audio::mp3_to_pcm24(&mp3)?);
    }
    if pcm.is_empty() {
        return Err("синтез вернул пустое аудио".into());
    }
    Ok(pcm)
}

/// Convenience deadline: `secs` from now.
pub fn deadline(secs: u64) -> Instant {
    Instant::now() + Duration::from_secs(secs)
}
