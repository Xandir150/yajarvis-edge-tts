//! Edge TTS provider for YaJarvis: Microsoft Edge neural voices
//! (Svetlana/Dmitry), free and without a key.
//! Returns PCM16 mono LE at 24 kHz.

pub mod audio;
pub mod drm;
pub mod edge;
pub mod google;
pub mod text;

use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

/// Frequent short phrases ("Да?", "Готово", service replies) are
/// synthesized once per plugin run; repeats cost no Edge request and
/// cannot hit 429. In-memory only, LRU, bounded.
static CACHE: OnceLock<Mutex<Vec<(String, Vec<u8>)>>> = OnceLock::new();
const CACHE_MAX_ENTRIES: usize = 48;
const CACHE_MAX_BYTES: usize = 8 << 20;
const CACHE_MAX_CHARS: usize = 300;

fn cache_get(key: &str) -> Option<Vec<u8>> {
    let mut cache = CACHE.get_or_init(|| Mutex::new(Vec::new())).lock().unwrap_or_else(|e| e.into_inner());
    let pos = cache.iter().position(|(k, _)| k == key)?;
    let entry = cache.remove(pos);
    let pcm = entry.1.clone();
    cache.push(entry);
    Some(pcm)
}

fn cache_put(key: String, pcm: &[u8]) {
    if pcm.len() > CACHE_MAX_BYTES / 4 {
        return;
    }
    let mut cache = CACHE.get_or_init(|| Mutex::new(Vec::new())).lock().unwrap_or_else(|e| e.into_inner());
    cache.retain(|(k, _)| k != &key);
    cache.push((key, pcm.to_vec()));
    while cache.len() > CACHE_MAX_ENTRIES
        || cache.iter().map(|(_, v)| v.len()).sum::<usize>() > CACHE_MAX_BYTES
    {
        cache.remove(0);
    }
}

#[derive(Clone, Debug)]
pub struct SynthSettings {
    /// Short Edge voice name, e.g. ru-RU-SvetlanaNeural.
    pub edge_voice: String,
    pub rate_pct: i32,
    pub pitch_hz: i32,
    /// Optional user Google Cloud TTS key: fallback only when Edge
    /// keeps failing. Empty = no fallback.
    pub google_api_key: String,
}

impl Default for SynthSettings {
    fn default() -> Self {
        SynthSettings {
            edge_voice: "ru-RU-SvetlanaNeural".into(),
            rate_pct: 0,
            pitch_hz: 0,
            google_api_key: String::new(),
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
    let has_fallback = !settings.google_api_key.trim().is_empty()
        && google::voice_for(short).is_some();
    let mut first_err: Option<String> = None;
    for chunk in &chunks {
        if Instant::now() >= deadline {
            if pcm.is_empty() {
                return Err("не хватило времени на синтез речи".into());
            }
            break;
        }
        let cache_key = format!("{short}|{}|{}|{chunk}", settings.rate_pct, settings.pitch_hz);
        if chunk.chars().count() <= CACHE_MAX_CHARS {
            if let Some(cached) = cache_get(&cache_key) {
                eprintln!("[edge-tts] cache hit, {} pcm bytes", cached.len());
                pcm.extend_from_slice(&cached);
                continue;
            }
        }
        // Per-part budget, NOT the whole 45 s core budget: live
        // 2026-12-29 a part retrying 429 for 27 s starved the player
        // queue, the session died ("нет ответа модели") and the rest
        // of the text never played. Cap Edge at 9 s per part (5 s
        // when Google fallback can take over): on failure return the
        // error fast so the core moves on to the next part, as in
        // 1.0.1, instead of losing the whole reply.
        let edge_budget = if has_fallback { 5 } else { 9 };
        let edge_deadline = (Instant::now() + Duration::from_secs(edge_budget)).min(deadline);
        let part = match client.synth_mp3(
            chunk,
            &full,
            settings.rate_pct,
            settings.pitch_hz,
            edge_deadline,
        ) {
            Ok(mp3) => match audio::mp3_to_pcm24(&mp3) {
                Ok(part) => {
                    if chunk.chars().count() <= CACHE_MAX_CHARS {
                        cache_put(cache_key, &part);
                    }
                    Ok(part)
                }
                Err(e) => Err(e),
            },
            Err(edge_err) if has_fallback => {
                eprintln!("[edge-tts] edge failed ({edge_err}), google fallback");
                // Report only the fallback's own error: carrying the
                // Edge "HTTP 429" text into the final error made the
                // core diagnose quota_exceeded even when Google
                // failed on a plain TLS EOF (live 2026-12-29).
                google::synth_pcm(
                    &settings.google_api_key,
                    chunk,
                    short,
                    settings.rate_pct,
                    settings.pitch_hz,
                    (Instant::now() + Duration::from_secs(12)).min(deadline),
                )
            }
            Err(e) => Err(e),
        };
        match part {
            Ok(part) => pcm.extend_from_slice(&part),
            // One failed chunk must not kill the rest of the reply:
            // skip it and keep synthesizing the remaining chunks;
            // the error surfaces only if nothing was synthesized.
            Err(e) => {
                eprintln!("[edge-tts] chunk failed, continuing: {e}");
                if first_err.is_none() {
                    first_err = Some(e);
                }
            }
        }
    }
    if pcm.is_empty() {
        return Err(first_err.unwrap_or_else(|| "синтез вернул пустое аудио".into()));
    }
    Ok(pcm)
}

/// Convenience deadline: `secs` from now.
pub fn deadline(secs: u64) -> Instant {
    Instant::now() + Duration::from_secs(secs)
}

#[cfg(test)]
mod cache_tests {
    use super::*;

    #[test]
    fn cache_lru_roundtrip() {
        cache_put("test-key-1".into(), &[1, 2, 3, 4]);
        assert_eq!(cache_get("test-key-1"), Some(vec![1, 2, 3, 4]));
        assert_eq!(cache_get("test-key-missing"), None);
    }
}
