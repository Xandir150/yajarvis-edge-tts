//! Optional fallback: Google Cloud TTS with the user's own API key,
//! used only when Edge keeps failing (429/reset) until its budget.
//! Without a key in settings this path never runs — the plugin has
//! no access to the Google plugin's key.

use std::io::{Read, Write};
use std::time::Instant;

use crate::{audio, edge};

pub fn voice_for(edge_voice: &str) -> Option<&'static str> {
    if edge_voice.contains("Dmitry") {
        Some("ru-RU-Wavenet-D")
    } else if edge_voice.starts_with("ru-") {
        Some("ru-RU-Wavenet-C")
    } else {
        None
    }
}

pub fn synth_pcm(
    api_key: &str,
    text: &str,
    edge_voice: &str,
    rate_pct: i32,
    pitch_hz: i32,
    deadline: Instant,
) -> Result<Vec<u8>, String> {
    let key = api_key.trim();
    if key.is_empty() {
        return Err("нет ключа Google для fallback".into());
    }
    let voice = voice_for(edge_voice)
        .ok_or_else(|| format!("Google fallback не знает голос {edge_voice}"))?;
    let body = serde_json::json!({
        "input": { "text": text },
        "voice": { "languageCode": "ru-RU", "name": voice },
        "audioConfig": {
            "audioEncoding": "LINEAR16",
            "sampleRateHertz": audio::RATE,
            "speakingRate": (1.0 + rate_pct as f64 / 100.0).clamp(0.25, 2.0),
            "pitch": (pitch_hz as f64 / 5.0).clamp(-20.0, 20.0),
        }
    })
    .to_string();
    let mut stream = edge::tls_connect("texttospeech.googleapis.com", deadline)?;
    let req = format!(
        "POST /v1/text:synthesize?key={key} HTTP/1.1\r\n\
         Host: texttospeech.googleapis.com\r\n\
         Content-Type: application/json\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream
        .write_all(req.as_bytes())
        .map_err(|e| format!("Google fallback: отправка не удалась: {e}"))?;
    let mut raw = Vec::new();
    let mut buf = [0u8; 16384];
    loop {
        if Instant::now() >= deadline {
            return Err("Google fallback не успел вовремя".into());
        }
        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => raw.extend_from_slice(&buf[..n]),
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                continue
            }
            Err(e) => return Err(format!("Google fallback: чтение ответа: {e}")),
        }
        if raw.len() > (16 << 20) {
            return Err("Google fallback: ответ слишком большой".into());
        }
    }
    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or("Google fallback: некорректный HTTP-ответ")?;
    let head = String::from_utf8_lossy(&raw[..split]).to_string();
    let status: u16 = head
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let mut payload = &raw[split + 4..];
    let decoded;
    if head.to_ascii_lowercase().contains("transfer-encoding: chunked") {
        decoded = dechunk(payload);
        payload = &decoded;
    }
    let text_body = String::from_utf8_lossy(payload).to_string();
    if status != 200 {
        let msg = serde_json::from_str::<serde_json::Value>(&text_body)
            .ok()
            .and_then(|v| v["error"]["message"].as_str().map(str::to_string))
            .unwrap_or_else(|| format!("HTTP {status}"));
        return Err(format!("Google fallback отклонил запрос: {}", msg.replace(key, "***")));
    }
    let value: serde_json::Value = serde_json::from_str(&text_body)
        .map_err(|_| "Google fallback вернул некорректный JSON".to_string())?;
    let b64 = value["audioContent"]
        .as_str()
        .ok_or("в ответе Google fallback нет audioContent")?;
    let pcm = audio::wav_to_pcm(&audio::b64_decode(b64)?);
    if pcm.is_empty() {
        return Err("Google fallback вернул пустое аудио".into());
    }
    eprintln!("[edge-tts] google fallback ok, {} pcm bytes", pcm.len());
    Ok(pcm)
}

fn dechunk(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut pos = 0;
    while pos < data.len() {
        let Some(nl) = data[pos..].windows(2).position(|w| w == b"\r\n") else { break };
        let size_str = String::from_utf8_lossy(&data[pos..pos + nl]);
        let Ok(size) = usize::from_str_radix(size_str.trim().split(';').next().unwrap_or(""), 16)
        else { break };
        pos += nl + 2;
        if size == 0 || pos + size > data.len() {
            break;
        }
        out.extend_from_slice(&data[pos..pos + size]);
        pos += size + 2;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn voice_mapping_and_dechunk() {
        assert_eq!(voice_for("ru-RU-SvetlanaNeural"), Some("ru-RU-Wavenet-C"));
        assert_eq!(voice_for("ru-RU-DmitryNeural"), Some("ru-RU-Wavenet-D"));
        assert_eq!(voice_for("uk-UA-PolinaNeural"), None);
        assert_eq!(dechunk(b"3\r\nabc\r\n2\r\nde\r\n0\r\n\r\n"), b"abcde");
    }

    #[test]
    fn empty_key_is_clear_error() {
        let err = synth_pcm("", "привет", "ru-RU-SvetlanaNeural", 0, 0,
            Instant::now() + Duration::from_secs(5)).unwrap_err();
        assert!(err.contains("ключа Google"));
    }
}
