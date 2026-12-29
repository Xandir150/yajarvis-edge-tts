//! Optional fallback: Google Cloud TTS with the user's own API key,
//! used only when Edge keeps failing (429/reset) until its budget.
//! Without a key in settings this path never runs — the plugin has
//! no access to the Google plugin's key.
//!
//! Transport is raw HTTP/1.1 over rustls with `Connection: close`.
//! Google often closes the TCP connection without a TLS close_notify,
//! so rustls reports "peer closed connection without sending TLS
//! close_notify" (UnexpectedEof) even when the full body already
//! arrived — live 2026-12-29 this killed the fallback part and the
//! core diagnosed quota_exceeded. Hence: stop reading as soon as the
//! body is complete per Content-Length / chunked terminator, treat
//! EOF/reset after bytes arrived as end-of-body (parsing validates),
//! and retry transient failures 2-3 times inside the deadline.

use std::io::{Read, Write};
use std::time::{Duration, Instant};

use crate::{audio, edge};

const MAX_ATTEMPTS: u32 = 3;

pub fn voice_for(edge_voice: &str) -> Option<&'static str> {
    if edge_voice.contains("Dmitry") {
        Some("ru-RU-Wavenet-D")
    } else if edge_voice.starts_with("ru-") {
        Some("ru-RU-Wavenet-C")
    } else {
        None
    }
}

/// (message, retryable)
type FallbackError = (String, bool);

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

    let mut last_err = String::new();
    for attempt in 1..=MAX_ATTEMPTS {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining < Duration::from_millis(600) {
            break;
        }
        // Split the remaining budget across the attempts left, so a
        // hung first attempt cannot eat the whole deadline and the
        // retries actually happen. A quick failure leaves more for
        // the next attempt.
        let attempts_left = (MAX_ATTEMPTS - attempt + 1) as u32;
        let attempt_deadline = Instant::now() + remaining / attempts_left;
        match synth_once(key, &body, attempt_deadline) {
            Ok(pcm) => {
                eprintln!("[edge-tts] google fallback ok, {} pcm bytes", pcm.len());
                return Ok(pcm);
            }
            Err((msg, retryable)) => {
                last_err = msg;
                if !retryable || attempt == MAX_ATTEMPTS {
                    break;
                }
                let pause = Duration::from_millis(if attempt == 1 { 400 } else { 900 });
                eprintln!("[edge-tts] google fallback retrying after: {last_err}");
                if Instant::now() + pause + Duration::from_millis(600) >= deadline {
                    break;
                }
                std::thread::sleep(pause);
            }
        }
    }
    if last_err.is_empty() {
        last_err = "Google fallback не успел вовремя".into();
    }
    Err(last_err)
}

fn synth_once(key: &str, body: &str, deadline: Instant) -> Result<Vec<u8>, FallbackError> {
    let mut stream = edge::tls_connect("texttospeech.googleapis.com", deadline)
        .map_err(|e| (format!("Google fallback: подключение: {e}"), true))?;
    let req = format!(
        "POST /v1/text:synthesize?key={key} HTTP/1.1\r\n\
         Host: texttospeech.googleapis.com\r\n\
         Content-Type: application/json\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream
        .write_all(req.as_bytes())
        .map_err(|e| (format!("Google fallback: отправка не удалась: {e}"), true))?;
    let raw = read_response(&mut stream, deadline)?;
    parse_response(&raw, key)
}

/// Read until the body is complete per the headers, clean EOF, or a
/// TLS/TCP close without close_notify after bytes arrived (treated
/// as end-of-body; `parse_response` validates completeness).
fn read_response(
    stream: &mut impl Read,
    deadline: Instant,
) -> Result<Vec<u8>, FallbackError> {
    let mut raw = Vec::new();
    let mut buf = [0u8; 16384];
    loop {
        if response_complete(&raw) {
            break;
        }
        if Instant::now() >= deadline {
            return Err(("Google fallback не успел вовремя".into(), true));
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
            // rustls UnexpectedEof ("peer closed connection without
            // sending TLS close_notify") and plain resets: if we
            // already hold bytes, let the parser judge them instead
            // of failing a complete body.
            Err(e) if is_close_error(&e) && !raw.is_empty() => break,
            Err(e) => {
                return Err((format!("Google fallback: чтение ответа: {e}"), true));
            }
        }
        if raw.len() > (16 << 20) {
            return Err(("Google fallback: ответ слишком большой".into(), false));
        }
    }
    Ok(raw)
}

fn is_close_error(e: &std::io::Error) -> bool {
    if matches!(
        e.kind(),
        std::io::ErrorKind::UnexpectedEof
            | std::io::ErrorKind::ConnectionReset
            | std::io::ErrorKind::ConnectionAborted
            | std::io::ErrorKind::BrokenPipe
    ) {
        return true;
    }
    let msg = e.to_string().to_ascii_lowercase();
    msg.contains("close_notify") || msg.contains("unexpected eof")
}

/// True once headers are in and the body satisfies Content-Length
/// or the chunked terminator arrived — no need to wait for close.
fn response_complete(raw: &[u8]) -> bool {
    let Some(split) = header_split(raw) else { return false };
    let head = String::from_utf8_lossy(&raw[..split]).to_ascii_lowercase();
    let payload = &raw[split + 4..];
    if head.contains("transfer-encoding: chunked") {
        return dechunk(payload).1;
    }
    if let Some(len) = content_length(&head) {
        return payload.len() >= len;
    }
    false
}

fn header_split(raw: &[u8]) -> Option<usize> {
    raw.windows(4).position(|w| w == b"\r\n\r\n")
}

fn content_length(head_lower: &str) -> Option<usize> {
    head_lower.lines().find_map(|line| {
        line.strip_prefix("content-length:")
            .and_then(|v| v.trim().parse().ok())
    })
}

fn parse_response(raw: &[u8], key: &str) -> Result<Vec<u8>, FallbackError> {
    let split = header_split(raw)
        .ok_or_else(|| ("Google fallback: некорректный HTTP-ответ".to_string(), true))?;
    let head = String::from_utf8_lossy(&raw[..split]).to_string();
    let status: u16 = head
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let head_lower = head.to_ascii_lowercase();
    let mut payload = &raw[split + 4..];
    let decoded;
    if head_lower.contains("transfer-encoding: chunked") {
        let (body, complete) = dechunk(payload);
        if !complete && status == 200 {
            return Err(("Google fallback: ответ оборвался".into(), true));
        }
        decoded = body;
        payload = &decoded;
    } else if let Some(len) = content_length(&head_lower) {
        if payload.len() < len && status == 200 {
            return Err(("Google fallback: ответ оборвался".into(), true));
        }
        payload = &payload[..payload.len().min(len)];
    }
    let text_body = String::from_utf8_lossy(payload).to_string();
    if status != 200 {
        let msg = serde_json::from_str::<serde_json::Value>(&text_body)
            .ok()
            .and_then(|v| v["error"]["message"].as_str().map(str::to_string))
            .unwrap_or_else(|| format!("HTTP {status}"));
        // 429/5xx from Google itself may pass on retry; a rejected
        // key/request (400/401/403) will not.
        let retryable = status == 429 || status >= 500;
        return Err((
            format!(
                "Google fallback отклонил запрос: {}",
                msg.replace(key, "***")
            ),
            retryable,
        ));
    }
    let value: serde_json::Value = serde_json::from_str(&text_body)
        .map_err(|_| ("Google fallback вернул некорректный JSON".to_string(), true))?;
    let b64 = value["audioContent"]
        .as_str()
        .ok_or_else(|| ("в ответе Google fallback нет audioContent".to_string(), true))?;
    let pcm = audio::wav_to_pcm(
        &audio::b64_decode(b64).map_err(|e| (e, true))?,
    );
    if pcm.is_empty() {
        return Err(("Google fallback вернул пустое аудио".into(), true));
    }
    Ok(pcm)
}

/// Returns (decoded body, terminator seen).
fn dechunk(data: &[u8]) -> (Vec<u8>, bool) {
    let mut out = Vec::new();
    let mut pos = 0;
    while pos < data.len() {
        let Some(nl) = data[pos..].windows(2).position(|w| w == b"\r\n") else {
            return (out, false);
        };
        let size_str = String::from_utf8_lossy(&data[pos..pos + nl]);
        let Ok(size) = usize::from_str_radix(size_str.trim().split(';').next().unwrap_or(""), 16)
        else {
            return (out, false);
        };
        pos += nl + 2;
        if size == 0 {
            return (out, true);
        }
        if pos + size > data.len() {
            return (out, false);
        }
        out.extend_from_slice(&data[pos..pos + size]);
        pos += size + 2; // chunk + trailing CRLF (may be split; bounds checked above)
    }
    (out, false)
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
        assert_eq!(dechunk(b"3\r\nabc\r\n2\r\nde\r\n0\r\n\r\n"), (b"abcde".to_vec(), true));
        assert_eq!(dechunk(b"3\r\nabc\r\n"), (b"abc".to_vec(), false));
    }

    #[test]
    fn empty_key_is_clear_error() {
        let err = synth_pcm("", "привет", "ru-RU-SvetlanaNeural", 0, 0,
            Instant::now() + Duration::from_secs(5)).unwrap_err();
        assert!(err.contains("ключа Google"));
    }

    fn ok_response(body: &str) -> Vec<u8> {
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
        .into_bytes()
    }

    #[test]
    fn completeness_by_content_length_and_chunked() {
        let full = ok_response("{\"audioContent\":\"AA==\"}");
        assert!(response_complete(&full));
        assert!(!response_complete(&full[..full.len() - 3]));
        let chunked = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n0\r\n\r\n";
        assert!(response_complete(chunked));
        assert!(!response_complete(&chunked[..chunked.len() - 5]));
        assert!(!response_complete(b"HTTP/1.1 200 OK\r\n"));
    }

    /// Reader that yields the bytes, then fails like rustls does when
    /// Google closes without close_notify.
    struct EofReader {
        data: Vec<u8>,
        pos: usize,
    }
    impl Read for EofReader {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            if self.pos < self.data.len() {
                let n = (self.data.len() - self.pos).min(buf.len());
                buf[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
                self.pos += n;
                Ok(n)
            } else {
                Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "peer closed connection without sending TLS close_notify",
                ))
            }
        }
    }

    #[test]
    fn unexpected_eof_after_complete_body_is_ok() {
        // WAV header + 4 PCM bytes, base64 via the plugin encoder.
        let mut wav = b"RIFF".to_vec();
        wav.extend_from_slice(&[36, 0, 0, 0]);
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&[16, 0, 0, 0, 1, 0, 1, 0]);
        wav.extend_from_slice(&24_000u32.to_le_bytes());
        wav.extend_from_slice(&48_000u32.to_le_bytes());
        wav.extend_from_slice(&[2, 0, 16, 0]);
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&4u32.to_le_bytes());
        wav.extend_from_slice(&[1, 0, 2, 0]);
        let body = format!(
            "{{\"audioContent\":\"{}\"}}",
            audio::b64_encode(&wav)
        );
        // No Content-Length: close-delimited, then unexpected EOF.
        let raw = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\r\n{body}")
            .into_bytes();
        let mut reader = EofReader { data: raw, pos: 0 };
        let got = read_response(&mut reader, Instant::now() + Duration::from_secs(5))
            .expect("EOF after body must not fail");
        let pcm = parse_response(&got, "key").expect("complete body parses");
        assert!(!pcm.is_empty());
    }

    #[test]
    fn truncated_body_is_retryable_error() {
        let full = ok_response("{\"audioContent\":\"AA==\"}");
        let truncated = &full[..full.len() - 5];
        let (msg, retryable) = parse_response(truncated, "key").unwrap_err();
        assert!(msg.contains("оборвался"), "{msg}");
        assert!(retryable);
    }

    #[test]
    fn google_429_retryable_403_not() {
        for (status, want) in [(429u16, true), (503, true), (403, false), (400, false)] {
            let body = "{\"error\":{\"message\":\"nope\"}}";
            let raw = format!(
                "HTTP/1.1 {status} X\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            )
            .into_bytes();
            let (_, retryable) = parse_response(&raw, "key").unwrap_err();
            assert_eq!(retryable, want, "status {status}");
        }
    }
}
