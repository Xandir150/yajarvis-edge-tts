//! Плагин «Edge TTS» для YaJarvis: провайдер озвучки (tts) для режима
//! «Свой пайплайн (STT → LLM → TTS)». Голоса Microsoft Edge Светлана и
//! Дмитрий — бесплатно, без ключа, текст читается дословно.
//!
//! Контракт ядра: `tts.speak {text, voice, model, language}` ->
//! `{audio: base64 PCM16 mono LE, rate: 24000}` (ядро ждёт 45 с,
//! внутренний потолок — 40 с), `tts.voices`, `panel.action`.
//! Стриминга в TTS-контракте нет: длинный текст режется на предложения,
//! синтезируется по частям и склеивается в один PCM.

use std::sync::{Arc, Mutex};
use std::time::Instant;

use edge_tts::{audio, synthesize, SynthSettings};
use jarvis_plugin_sdk::{json, process, Map, Plugin, Response, Value};

#[derive(Clone, Default)]
struct Settings {
    synth: SynthSettings,
}

impl Settings {
    fn from_map(m: &Map<String, Value>) -> Self {
        let get = |k: &str| m.get(k).and_then(Value::as_str).unwrap_or("").trim().to_string();
        let num = |k: &str| -> i32 {
            m.get(k)
                .and_then(|v| v.as_f64().or_else(|| v.as_str().and_then(|s| s.parse().ok())))
                .map(|v| v.round() as i32)
                .unwrap_or(0)
        };
        let voice = get("voice");
        Settings {
            synth: SynthSettings {
                edge_voice: if voice.contains("Dmitry") {
                    "ru-RU-DmitryNeural".into()
                } else {
                    "ru-RU-SvetlanaNeural".into()
                },
                rate_pct: num("rate").clamp(-50, 50),
                pitch_hz: num("pitch").clamp(-50, 50),
                google_api_key: get("google_api_key"),
            },
        }
    }

    fn voice_label(&self) -> String {
        if self.synth.edge_voice.contains("Dmitry") {
            "Дмитрий (Edge)".into()
        } else {
            "Светлана (Edge)".into()
        }
    }
}

struct EdgeTtsPlugin {
    settings: Arc<Mutex<Settings>>,
}

const HOWTO: &str = "Edge TTS — озвучка для «Своего пайплайна (STT → LLM → TTS)». \
1) Профиль ассистента → «Модель» → «Свой пайплайн». \
2) На шаге TTS выберите Edge TTS и голос Светлана или Дмитрий. \
3) Ключ не нужен: голоса Microsoft Edge бесплатны, текст читается дословно. \
Скорость и высота — ползунками в этой карточке. \
Проверить синтез можно кнопкой в этой карточке.";

impl EdgeTtsPlugin {
    fn tts_speak(&self, params: Value) -> Response<'_> {
        let settings = self.settings.lock().unwrap().clone();
        Box::pin(async move {
            let text = params["text"].as_str().unwrap_or("").trim().to_string();
            let voice = params["voice"].as_str().unwrap_or("").trim().to_string();
            if text.is_empty() {
                return Err("пустой текст для озвучки".to_string());
            }
            let started = Instant::now();
            // Ядро ждёт tts.speak 45 с; ретраи 429 живут внутри этого бюджета.
            let deadline = edge_tts::deadline(43);
            let result = tokio::task::spawn_blocking(move || {
                synthesize(&settings.synth, &text, &voice, deadline)
            })
            .await;
            match result {
                Ok(Ok(pcm)) => {
                    let (secs, _, _) = audio::pcm_stats(&pcm);
                    eprintln!(
                        "[edge-tts] tts.speak pcm={} secs={secs:.1} ms={}",
                        pcm.len(),
                        started.elapsed().as_millis()
                    );
                    Ok(json!({"audio": audio::b64_encode(&pcm), "rate": audio::RATE}))
                }
                Ok(Err(e)) => {
                    eprintln!("[edge-tts] tts.speak error: {e}");
                    Err(e)
                }
                Err(e) => Err(format!("внутренняя ошибка плагина Edge TTS: {e}")),
            }
        })
    }

    fn panel_action(&self, params: Value) -> Response<'_> {
        let settings = self.settings.lock().unwrap().clone();
        Box::pin(async move {
            let action = params["action"].as_str().unwrap_or("").to_string();
            let result = tokio::task::spawn_blocking(move || match action.as_str() {
                "how-to" => json!({"message": HOWTO}),
                "test" => {
                    let started = Instant::now();
                    // Ядро ждёт panel.action 21 с.
                    let deadline = edge_tts::deadline(18);
                    match synthesize(
                        &settings.synth,
                        "Привет! Это проверка синтеза речи.",
                        "",
                        deadline,
                    ) {
                        Ok(pcm) => {
                            let (secs, rms, _) = audio::pcm_stats(&pcm);
                            json!({"message": format!(
                                "Синтез работает: {}, аудио {:.1} с, получено за {:.1} с (уровень RMS {:.2}). \
                                 Теперь выберите Edge TTS на шаге TTS в «Своём пайплайне».",
                                settings.voice_label(),
                                secs,
                                started.elapsed().as_secs_f64(),
                                rms
                            )})
                        }
                        Err(e) => json!({"message": format!("Синтез не удался: {e}")}),
                    }
                }
                _ => json!({"message": "Неизвестное действие."}),
            })
            .await;
            match result {
                Ok(value) => Ok(value),
                Err(e) => {
                    eprintln!("[edge-tts] panel.action task failed: {e}");
                    Ok(json!({"message": "Внутренняя ошибка плагина, попробуйте ещё раз."}))
                }
            }
        })
    }
}

impl Plugin for EdgeTtsPlugin {
    fn configure(&self, settings: Map<String, Value>) {
        *self.settings.lock().unwrap() = Settings::from_map(&settings);
        eprintln!("[edge-tts] configure");
    }

    fn request(&self, method: &str, params: Value) -> Response<'_> {
        match method {
            "tts.speak" => self.tts_speak(params),
            "tts.voices" => Box::pin(async move {
                Ok(json!([
                    {"id": "ru-RU-SvetlanaNeural", "name": "Светлана", "note": "Microsoft Edge, бесплатно, без ключа"},
                    {"id": "ru-RU-DmitryNeural", "name": "Дмитрий", "note": "Microsoft Edge, бесплатно, без ключа"}
                ]))
            }),
            "panel.action" => self.panel_action(params),
            "command" => Box::pin(async move { Ok(Value::Null) }),
            "voice.command" => Box::pin(async move { Ok(json!({"status": "declined"})) }),
            other => {
                eprintln!("[edge-tts] unknown method {other}");
                Box::pin(async move { Ok(Value::Null) })
            }
        }
    }
}

#[tokio::main(flavor = "multi_thread", worker_threads = 2)]
async fn main() -> std::io::Result<()> {
    #[allow(deprecated)]
    let _ = rustls::crypto::CryptoProvider::install_default(
        rustls::crypto::ring::default_provider(),
    );
    eprintln!("[edge-tts] starting (tts provider: Edge voices)");
    process::serve(|init| {
        Ok(Box::new(EdgeTtsPlugin {
            settings: Arc::new(Mutex::new(Settings::from_map(&init.settings))),
        }))
    })
    .await
}
