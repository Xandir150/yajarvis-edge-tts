//! Microsoft Edge read-aloud client (the protocol of the `edge-tts`
//! project): one WebSocket per chunk, MP3 back, decoded to PCM by the
//! caller. No account and no key; the request carries the public
//! trusted-client token and a Sec-MS-GEC v2 token (see `drm.rs`).
//!
//! Verified live 2026-12-27: `raw-24khz-16bit-mono-pcm` and the other
//! raw/riff PCM formats are silently refused by this endpoint (the
//! connection closes after `response`, no audio), only MP3 formats
//! return audio. Hence the MP3 decoder in `audio.rs`.

use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use tungstenite::client::client_with_config;
use tungstenite::handshake::HandshakeError;
use tungstenite::protocol::WebSocketConfig;
use tungstenite::{Error as WsError, Message};

use crate::drm;

/// Microsoft migrated Edge Read Aloud to `api.msedgeservices.com`
/// with the Sec-MS-GEC v2 token. The legacy host
/// `speech.platform.bing.com` only resets connections now (seen live
/// 2026-12-29: parts were lost after retries burned on it), so it is
/// gone: retries stay on the working endpoint.
struct Endpoint {
    host: &'static str,
    path: &'static str,
    key_param: &'static str,
    gec_version: &'static str,
    ua_major: &'static str,
}
const ENDPOINT: Endpoint = Endpoint {
    host: "api.msedgeservices.com",
    path: "/tts/cognitiveservices/websocket/v1",
    key_param: "Ocp-Apim-Subscription-Key",
    gec_version: "2-155.0.4283.45",
    ua_major: "155",
};
/// Core may call tts.speak for many phrases in parallel; Microsoft
/// resets/429s connection bursts, so syntheses are serialized and
/// paced, and the endpoint that last worked is tried first.
static SYNTH_LOCK: OnceLock<Mutex<()>> = OnceLock::new();
/// After a 429 every following part waits out the cooldown instead of
/// hammering Microsoft in a burst and collecting more 429s.
static COOLDOWN_UNTIL: OnceLock<Mutex<Option<Instant>>> = OnceLock::new();
static LAST_CONNECT: OnceLock<Mutex<Option<Instant>>> = OnceLock::new();
const OUTPUT_FORMAT: &str = "audio-24khz-48kbitrate-mono-mp3";

pub struct EdgeClient {
    /// Server clock minus local clock, learned from a 403 `Date` header.
    clock_skew_secs: f64,
}

impl Default for EdgeClient {
    fn default() -> Self {
        Self::new()
    }
}

impl EdgeClient {
    pub fn new() -> Self {
        EdgeClient {
            clock_skew_secs: 0.0,
        }
    }

    /// Synthesize one chunk; returns MP3 bytes. Retry 429/reset with
    /// short backoff, but only inside the caller's per-part deadline
    /// (<=9 s, see lib.rs): blocking longer starves the core player
    /// queue and kills the whole session. One clock-skew retry on 403.
    pub fn synth_mp3(
        &mut self,
        text: &str,
        full_voice: &str,
        rate_pct: i32,
        pitch_hz: i32,
        deadline: Instant,
    ) -> Result<Vec<u8>, String> {
        let _guard = SYNTH_LOCK
            .get_or_init(|| Mutex::new(()))
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        // Queued behind another part while the budget ticked away:
        // fail fast, the core skips to the next part.
        if deadline <= Instant::now() + Duration::from_millis(1200) {
            return Err("Edge: не хватило бюджета части (очередь синтеза)".into());
        }
        let mut skew_retried = false;
        let mut attempt = 0u32;
        loop {
            attempt += 1;
            wait_cooldown(deadline);
            match self.synth_once(&ENDPOINT, text, full_voice, rate_pct, pitch_hz, deadline) {
                Ok(mp3) => {
                    eprintln!("[edge-tts] {} ok, {} mp3 bytes", ENDPOINT.host, mp3.len());
                    return Ok(mp3);
                }
                Err(SynthError::Forbidden(server_unix)) if !skew_retried => {
                    skew_retried = true;
                    if let Some(server_unix) = server_unix {
                        self.clock_skew_secs = server_unix - unix_now();
                    }
                }
                Err(e) => {
                    let pause = match &e {
                        SynthError::RateLimited(_) => {
                            let pause = backoff(attempt, 1200, 2500);
                            // Cooldown outlives this part's own sleep by
                            // the pacing gap, so the NEXT part does not
                            // burst straight into another 429 (before,
                            // it had ~0-80 ms left: meaningless).
                            set_cooldown(pause + Duration::from_millis(700));
                            pause
                        }
                        SynthError::Retryable(_) => backoff(attempt, 500, 1200),
                        _ => return Err(e.message()),
                    };
                    let msg = e.message();
                    eprintln!("[edge-tts] retrying after: {msg}");
                    if Instant::now() + pause + Duration::from_millis(800) >= deadline {
                        return Err(msg);
                    }
                    std::thread::sleep(pause);
                }
            }
        }
    }

    fn synth_once(
        &self,
        endpoint: &Endpoint,
        text: &str,
        full_voice: &str,
        rate_pct: i32,
        pitch_hz: i32,
        deadline: Instant,
    ) -> Result<Vec<u8>, SynthError> {
        let url = format!(
            "wss://{}{}?{}={}&ConnectionId={}&Sec-MS-GEC={}&Sec-MS-GEC-Version={}",
            endpoint.host,
            endpoint.path,
            endpoint.key_param,
            drm::TRUSTED_CLIENT_TOKEN,
            random_hex(16),
            drm::sec_ms_gec_v2(unix_now() + self.clock_skew_secs),
            endpoint.gec_version
        );
        let request = tungstenite::http::Request::builder()
            .uri(&url)
            .header(
                "User-Agent",
                format!(
                    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 \
                     (KHTML, like Gecko) Chrome/{}.0.0.0 Safari/537.36 Edg/{}.0.0.0",
                    endpoint.ua_major, endpoint.ua_major
                ),
            )
            .header("Accept-Encoding", "gzip, deflate, br, zstd")
            .header("Accept-Language", "en-US,en;q=0.9")
            .header("Pragma", "no-cache")
            .header("Cache-Control", "no-cache")
            .header(
                "Origin",
                "chrome-extension://jdiccldimpdaibmpdkjnbmckianbfold",
            )
            .header("Cookie", format!("muid={};", random_hex(16).to_uppercase()))
            // client_with_config takes the request as-is: the upgrade
            // headers tungstenite would generate for a bare URL go here.
            .header("Host", endpoint.host)
            .header("Connection", "Upgrade")
            .header("Upgrade", "websocket")
            .header("Sec-WebSocket-Version", "13")
            .header(
                "Sec-WebSocket-Key",
                crate::audio::b64_encode(&random_bytes(16)),
            )
            .body(())
            .map_err(|e| SynthError::Other(format!("не удалось собрать запрос Edge: {e}")))?;

        pace_connections();
        let stream = tls_connect(endpoint.host, deadline).map_err(SynthError::Other)?;
        let config = WebSocketConfig::default()
            .max_message_size(Some(16 << 20))
            .max_frame_size(Some(16 << 20));
        let (mut ws, _resp) = client_with_config(request, stream, Some(config)).map_err(|e| {
            match e {
                HandshakeError::Failure(WsError::Http(resp)) => {
                    let status = resp.status().as_u16();
                    if status == 403 {
                        let server_unix = resp
                            .headers()
                            .get("date")
                            .and_then(|v| v.to_str().ok())
                            .and_then(parse_http_date);
                        SynthError::Forbidden(server_unix)
                    } else if status == 429 {
                        SynthError::RateLimited(
                            "Edge ограничил частоту запросов (HTTP 429)".into(),
                        )
                    } else if status >= 500 {
                        SynthError::Retryable(format!(
                            "Edge временно недоступен: HTTP {status}"
                        ))
                    } else {
                        SynthError::Other(format!(
                            "Edge отклонил подключение: HTTP {status}"
                        ))
                    }
                }
                HandshakeError::Failure(e) => {
                    SynthError::Retryable(format!("не удалось подключиться к Edge: {e}"))
                }
                HandshakeError::Interrupted(_) => {
                    SynthError::Retryable("подключение к Edge прервано".into())
                }
            }
        })?;

        let ts = date_string(unix_now() + self.clock_skew_secs);
        ws.send(Message::Text(
            format!(
                "X-Timestamp:{ts}\r\n\
                 Content-Type:application/json; charset=utf-8\r\n\
                 Path:speech.config\r\n\r\n\
                 {{\"context\":{{\"synthesis\":{{\"audio\":{{\"metadataoptions\":\
                 {{\"sentenceBoundaryEnabled\":\"false\",\"wordBoundaryEnabled\":\"false\"}},\
                 \"outputFormat\":\"{OUTPUT_FORMAT}\"}}}}}}}}\r\n"
            )
            .into(),
        ))
        .map_err(|e| SynthError::Other(format!("Edge: ошибка отправки конфига: {e}")))?;
        ws.send(Message::Text(
            format!(
                "X-RequestId:{}\r\n\
                 Content-Type:application/ssml+xml\r\n\
                 X-Timestamp:{ts}Z\r\n\
                 Path:ssml\r\n\r\n{}",
                random_hex(16),
                crate::text::ssml(text, full_voice, rate_pct, pitch_hz)
            )
            .into(),
        ))
        .map_err(|e| SynthError::Other(format!("Edge: ошибка отправки текста: {e}")))?;

        let mut audio: Vec<u8> = Vec::new();
        let mut turn_ended = false;
        loop {
            if Instant::now() >= deadline {
                return Err(SynthError::Other(
                    "Edge не успел синтезировать речь вовремя".into(),
                ));
            }
            match ws.read() {
                Ok(Message::Text(msg)) => {
                    if std::env::var_os("EDGE_TTS_DEBUG").is_some() {
                        eprintln!("[edge-tts debug] text: {}", &msg[..msg.len().min(300)]);
                    }
                    if header_path(msg.as_bytes()).as_deref() == Some("turn.end") {
                        turn_ended = true;
                        break;
                    }
                }
                Ok(Message::Binary(data)) => {
                    if let Some((path, payload)) = parse_binary(&data) {
                        if path == "audio" && !payload.is_empty() {
                            audio.extend_from_slice(payload);
                        }
                    }
                }
                Ok(Message::Ping(_)) => {
                    let _ = ws.flush();
                }
                Ok(Message::Close(_)) => break,
                Ok(_) => {}
                Err(WsError::Io(e))
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    continue;
                }
                Err(e) => {
                    if audio.is_empty() {
                        return Err(SynthError::Retryable(format!(
                            "соединение с Edge оборвалось: {e}"
                        )));
                    }
                    break;
                }
            }
        }
        let _ = ws.close(None);
        if audio.is_empty() {
            return Err(SynthError::Retryable(
                "Edge не вернул аудио (возможно, голос или текст не поддерживается)".into(),
            ));
        }
        if !turn_ended {
            eprintln!("[edge-tts] turn.end not seen, using {} mp3 bytes", audio.len());
        }
        Ok(audio)
    }
}

enum SynthError {
    Forbidden(Option<f64>),
    /// HTTP 429: long backoff + global cooldown for following parts.
    RateLimited(String),
    /// Dropped before any audio arrived; retry until the deadline.
    Retryable(String),
    Other(String),
}

impl SynthError {
    fn message(self) -> String {
        match self {
            SynthError::Forbidden(_) => {
                "Edge отклонил запрос (403): проверьте время на колонке, \
                 токен Sec-MS-GEC зависит от часов"
                    .into()
            }
            SynthError::RateLimited(m) | SynthError::Retryable(m) | SynthError::Other(m) => m,
        }
    }
}

fn backoff(attempt: u32, base_ms: u64, cap_ms: u64) -> Duration {
    let shift = (attempt - 1).min(5);
    let ms = (base_ms << shift).min(cap_ms);
    let jitter = (random_bytes(2)[0] as u64) * 400 / 255;
    Duration::from_millis(ms + jitter)
}

fn set_cooldown(pause: Duration) {
    let cell = COOLDOWN_UNTIL.get_or_init(|| Mutex::new(None));
    let mut until = cell.lock().unwrap_or_else(|e| e.into_inner());
    let target = Instant::now() + pause;
    if until.map(|u| u < target).unwrap_or(true) {
        *until = Some(target);
    }
}

fn wait_cooldown(deadline: Instant) {
    let cell = COOLDOWN_UNTIL.get_or_init(|| Mutex::new(None));
    let until = *cell.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(until) = until {
        let now = Instant::now();
        if until > now + Duration::from_millis(250)
            && until + Duration::from_millis(800) < deadline
        {
            eprintln!("[edge-tts] 429 cooldown {:?} before next part", until - now);
            std::thread::sleep(until - now);
        }
    }
}

fn pace_connections() {
    let cell = LAST_CONNECT.get_or_init(|| Mutex::new(None));
    let mut last = cell.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(prev) = *last {
        let elapsed = prev.elapsed();
        let min_gap = Duration::from_millis(700);
        if elapsed < min_gap {
            std::thread::sleep(min_gap - elapsed);
        }
    }
    *last = Some(Instant::now());
}

/// TCP + TLS to the endpoint. Roots: Mozilla (webpki) plus the system
/// store when present, so it works both on the speaker and behind a
/// local CA. Certificate verification is never disabled.
pub(crate) fn tls_connect(
    host: &str,
    deadline: Instant,
) -> Result<rustls::StreamOwned<rustls::ClientConnection, TcpStream>, String> {
    let remaining = deadline
        .checked_duration_since(Instant::now())
        .filter(|d| *d > Duration::from_millis(200))
        .ok_or("не хватило времени на подключение к Edge")?;
    let addrs: Vec<_> = (host, 443)
        .to_socket_addrs()
        .map_err(|e| format!("не удалось разрешить {host}: {e}"))?
        .collect();
    let mut last_err = String::new();
    let mut tcp = None;
    for addr in &addrs {
        match TcpStream::connect_timeout(addr, remaining.min(Duration::from_secs(10))) {
            Ok(s) => {
                tcp = Some(s);
                break;
            }
            Err(e) => last_err = e.to_string(),
        }
    }
    let tcp = tcp.ok_or_else(|| format!("не удалось подключиться к {host}: {last_err}"))?;
    let _ = tcp.set_nodelay(true);
    let io_timeout = remaining.min(Duration::from_secs(15));
    let _ = tcp.set_read_timeout(Some(io_timeout));
    let _ = tcp.set_write_timeout(Some(io_timeout));

    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let native = rustls_native_certs::load_native_certs();
    for cert in native.certs {
        let _ = roots.add(cert);
    }
    // ring provider: no post-quantum groups, fine for this endpoint and
    // the only provider that cross-compiles cleanly to musl armv7.
    #[allow(deprecated)]
    let provider = rustls::crypto::ring::default_provider();
    let config = rustls::ClientConfig::builder_with_provider(Arc::new(provider))
        .with_safe_default_protocol_versions()
        .map_err(|e| format!("ошибка TLS к Edge: {e}"))?
        .with_root_certificates(roots)
        .with_no_client_auth();
    let server_name = rustls::pki_types::ServerName::try_from(host.to_owned())
        .map_err(|e| format!("некорректное имя хоста Edge: {e}"))?;
    let conn = rustls::ClientConnection::new(Arc::new(config), server_name)
        .map_err(|e| format!("ошибка TLS к Edge: {e}"))?;
    let mut stream = rustls::StreamOwned::new(conn, tcp);
    // Drive the TLS handshake now so its errors are reported as such.
    stream
        .conn
        .complete_io(&mut stream.sock)
        .map_err(|e| format!("ошибка TLS к Edge: {e}"))?;
    Ok(stream)
}

/// `Path:` header of a text frame (`headers\r\n\r\nbody`).
fn header_path(msg: &[u8]) -> Option<String> {
    let head = msg
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|i| &msg[..i])
        .unwrap_or(msg);
    for line in head.split(|b| *b == b'\n') {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if let Some(v) = line.strip_prefix(b"Path:") {
            return Some(String::from_utf8_lossy(v).trim().to_string());
        }
    }
    None
}

/// Binary frame: u16 BE header length, headers, payload.
fn parse_binary(data: &[u8]) -> Option<(String, &[u8])> {
    if data.len() < 2 {
        return None;
    }
    let header_len = u16::from_be_bytes([data[0], data[1]]) as usize;
    if 2 + header_len > data.len() {
        return None;
    }
    let headers = &data[2..2 + header_len];
    let mut path = String::new();
    for line in headers.split(|b| *b == b'\n') {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if let Some(v) = line.strip_prefix(b"Path:") {
            path = String::from_utf8_lossy(v).trim().to_string();
        }
    }
    Some((path, &data[2 + header_len..]))
}

pub fn unix_now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

pub fn random_hex(bytes: usize) -> String {
    random_bytes(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

pub fn random_bytes(bytes: usize) -> Vec<u8> {
    let mut buf = vec![0u8; bytes];
    let filled = std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut buf))
        .is_ok();
    if !filled {
        // Fallback: time + pid xorshift. Only used for connection ids.
        let mut state = (unix_now() * 1e9) as u64 ^ (std::process::id() as u64) << 32 ^ 0x9E3779B97F4A7C15;
        for b in buf.iter_mut() {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            *b = state as u8;
        }
    }
    buf
}

// --- civil date conversion (no chrono dependency) ---

const DAYS: [&str; 7] = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];
const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

/// (year, month, day, hour, min, sec, weekday Mon=0) for a Unix timestamp.
fn civil(unix: i64) -> (i64, u32, u32, u32, u32, u32, usize) {
    let days = unix.div_euclid(86400);
    let secs = unix.rem_euclid(86400);
    // Howard Hinnant's civil_from_days; epoch shifted to 0000-03-01.
    let z = days + 719468;
    let era = z.div_euclid(146097);
    let doe = z.rem_euclid(146097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let year = if m <= 2 { y + 1 } else { y };
    let weekday = (days + 3).rem_euclid(7) as usize; // 1970-01-01 = Thursday
    (
        year,
        m,
        d,
        (secs / 3600) as u32,
        ((secs % 3600) / 60) as u32,
        (secs % 60) as u32,
        weekday,
    )
}

fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let mp = if m > 2 { m - 3 } else { m + 9 } as i64;
    let doy = (153 * mp + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

/// JS-style date string Edge expects in `X-Timestamp`.
pub fn date_string(unix: f64) -> String {
    let (y, m, d, hh, mm, ss, wd) = civil(unix as i64);
    format!(
        "{} {} {:02} {:04} {:02}:{:02}:{:02} GMT+0000 (Coordinated Universal Time)",
        DAYS[wd],
        MONTHS[(m - 1) as usize],
        d,
        y,
        hh,
        mm,
        ss
    )
}

/// Parse an HTTP `Date` header (RFC 1123) to a Unix timestamp.
pub fn parse_http_date(s: &str) -> Option<f64> {
    // "Sun, 27 Dec 2026 10:00:00 GMT"
    let parts: Vec<&str> = s.split_whitespace().collect();
    if parts.len() < 5 {
        return None;
    }
    let day: u32 = parts[1].parse().ok()?;
    let month = MONTHS.iter().position(|m| *m == parts[2])? as u32 + 1;
    let year: i64 = parts[3].parse().ok()?;
    let mut hms = parts[4].split(':');
    let hh: i64 = hms.next()?.parse().ok()?;
    let mm: i64 = hms.next()?.parse().ok()?;
    let ss: i64 = hms.next()?.parse().ok()?;
    Some((days_from_civil(year, month, day) * 86400 + hh * 3600 + mm * 60 + ss) as f64)
}

// Keep Write in scope for StreamOwned handshake helpers on some rustls versions.
#[allow(dead_code)]
fn _write_marker(s: &mut TcpStream) {
    let _ = s.flush();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates() {
        assert_eq!(
            date_string(0.0),
            "Thu Jan 01 1970 00:00:00 GMT+0000 (Coordinated Universal Time)"
        );
        // 2026-12-27 10:05:12 UTC was a Sunday.
        let ts = parse_http_date("Sun, 27 Dec 2026 10:05:12 GMT").unwrap();
        assert_eq!(
            date_string(ts),
            "Sun Dec 27 2026 10:05:12 GMT+0000 (Coordinated Universal Time)"
        );
    }

    #[test]
    fn binary_frame() {
        let headers = b"Path:audio\r\nContent-Type:audio/mpeg";
        let mut frame = (headers.len() as u16).to_be_bytes().to_vec();
        frame.extend_from_slice(headers);
        frame.extend_from_slice(&[0xFF, 0xF3, 1, 2]);
        let (path, payload) = parse_binary(&frame).unwrap();
        assert_eq!(path, "audio");
        assert_eq!(payload, &[0xFF, 0xF3, 1, 2]);
    }

    #[test]
    fn backoff_stays_short() {
        // 1.1.1: a part must never block the player queue for tens of
        // seconds; pauses are capped well under the 9 s part budget.
        for attempt in 1..=6 {
            assert!(backoff(attempt, 1200, 2500) <= Duration::from_millis(2900));
            assert!(backoff(attempt, 500, 1200) <= Duration::from_millis(1600));
        }
    }

    #[test]
    #[ignore = "live network test: cargo test -- --ignored"]
    fn live_edge_synth() {
        let mut client = EdgeClient::new();
        let voice = crate::text::full_voice_name("ru-RU-SvetlanaNeural").unwrap();
        let mp3 = client
            .synth_mp3(
                "Привет! Это проверка синтеза речи.",
                &voice,
                0,
                0,
                Instant::now() + Duration::from_secs(30),
            )
            .expect("live synth");
        let pcm = crate::audio::mp3_to_pcm24(&mp3).expect("decode");
        let (secs, rms, peak) = crate::audio::pcm_stats(&pcm);
        assert!(secs > 1.0 && rms > 0.01 && peak > 0.1, "{secs} {rms} {peak}");
    }
}
