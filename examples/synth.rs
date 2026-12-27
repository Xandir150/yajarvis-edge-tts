//! Live synthesis check: `cargo run --example synth -- "текст" [голос] [файл.wav]`
//! Writes a WAV (PCM16 mono 24 kHz) and prints duration/RMS/peak.

use std::time::Instant;

use edge_tts::{audio, synthesize, SynthSettings};

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let text = args
        .get(1)
        .cloned()
        .unwrap_or_else(|| "Привет! Это проверка синтеза речи.".into());
    let voice = args.get(2).cloned().unwrap_or_default();
    let out = args.get(3).cloned().unwrap_or_else(|| "synth.wav".into());
    let settings = SynthSettings {
        rate_pct: std::env::var("RATE").ok().and_then(|v| v.parse().ok()).unwrap_or(0),
        pitch_hz: std::env::var("PITCH").ok().and_then(|v| v.parse().ok()).unwrap_or(0),
        ..Default::default()
    };
    let started = Instant::now();
    let pcm = synthesize(&settings, &text, &voice, edge_tts::deadline(40))
        .expect("synthesis failed");
    let (secs, rms, peak) = audio::pcm_stats(&pcm);
    println!(
        "pcm_bytes={} rate={} secs={:.2} rms={:.3} peak={:.3} elapsed_ms={}",
        pcm.len(),
        audio::RATE,
        secs,
        rms,
        peak,
        started.elapsed().as_millis()
    );
    let mut wav = Vec::new();
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&((36 + pcm.len()) as u32).to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt ");
    wav.extend_from_slice(&16u32.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes()); // PCM
    wav.extend_from_slice(&1u16.to_le_bytes()); // mono
    wav.extend_from_slice(&audio::RATE.to_le_bytes());
    wav.extend_from_slice(&(audio::RATE * 2).to_le_bytes());
    wav.extend_from_slice(&2u16.to_le_bytes());
    wav.extend_from_slice(&16u16.to_le_bytes());
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&(pcm.len() as u32).to_le_bytes());
    wav.extend_from_slice(&pcm);
    std::fs::write(&out, wav).expect("write wav");
    println!("wrote {out}");
}
