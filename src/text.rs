//! Text preparation: cleanup, sentence chunking, SSML, voice names.

/// Remove control characters the service rejects; keep the text verbatim
/// otherwise (the point of this provider is reading exactly what it gets).
pub fn clean(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut last_space = true;
    for c in text.chars() {
        if c.is_control() {
            if !last_space {
                out.push(' ');
                last_space = true;
            }
            continue;
        }
        last_space = c == ' ';
        out.push(c);
    }
    out.trim().to_string()
}

/// Split into chunks of at most `max_chars` characters, preferring
/// sentence boundaries, then commas, then spaces. One chunk is one
/// synthesis request; chunks are concatenated as PCM by the caller.
pub fn chunk(text: &str, max_chars: usize) -> Vec<String> {
    let text = clean(text);
    if text.is_empty() {
        return Vec::new();
    }
    // Sentence-ish pieces, delimiter kept with the piece.
    let mut pieces: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        cur.push(c);
        if matches!(c, '.' | '!' | '?' | '…' | '\n')
            && chars.peek().map(|n| n.is_whitespace()).unwrap_or(true)
        {
            pieces.push(cur.trim().to_string());
            cur = String::new();
        }
    }
    if !cur.trim().is_empty() {
        pieces.push(cur.trim().to_string());
    }

    let mut chunks: Vec<String> = Vec::new();
    let mut cur = String::new();
    for piece in pieces {
        for part in split_long(&piece, max_chars) {
            if cur.is_empty() {
                cur = part;
            } else if cur.chars().count() + 1 + part.chars().count() <= max_chars {
                cur.push(' ');
                cur.push_str(&part);
            } else {
                chunks.push(cur);
                cur = part;
            }
        }
    }
    if !cur.is_empty() {
        chunks.push(cur);
    }
    chunks
}

fn split_long(piece: &str, max_chars: usize) -> Vec<String> {
    if piece.chars().count() <= max_chars {
        return vec![piece.to_string()];
    }
    let mut out = Vec::new();
    let mut rest = piece;
    while rest.chars().count() > max_chars {
        let cut_chars: String = rest.chars().take(max_chars).collect();
        let cut = cut_chars
            .rfind(|c| matches!(c, ',' | ';' | ':' | '—' | ' '))
            .filter(|i| *i > max_chars / 3)
            .map(|i| i + cut_chars[i..].chars().next().unwrap().len_utf8())
            .unwrap_or(cut_chars.len());
        let (head, tail) = rest.split_at(cut);
        if !head.trim().is_empty() {
            out.push(head.trim().to_string());
        }
        rest = tail.trim_start();
    }
    if !rest.is_empty() {
        out.push(rest.to_string());
    }
    out
}

pub fn escape_ssml(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(c),
        }
    }
    out
}

/// `ru-RU-SvetlanaNeural` -> the full name Edge itself sends:
/// `Microsoft Server Speech Text to Speech Voice (ru-RU, SvetlanaNeural)`.
/// The short form is silently refused by the read-aloud endpoint.
/// Returns None if the name does not look like an Edge voice.
pub fn full_voice_name(short: &str) -> Option<String> {
    let short = short.trim();
    if short.starts_with("Microsoft Server Speech Text to Speech Voice (") {
        return Some(short.to_string());
    }
    // lang[-Script]-REGION-NameNeural
    let parts: Vec<&str> = short.split('-').collect();
    if parts.len() < 3 {
        return None;
    }
    let name = parts[parts.len() - 1];
    if !name.ends_with("Neural") || name.len() <= "Neural".len() {
        return None;
    }
    let lang_parts = &parts[..parts.len() - 1];
    // Region is the last all-uppercase part; everything before is language.
    let region_idx = lang_parts
        .iter()
        .rposition(|p| p.len() >= 2 && p.chars().all(|c| c.is_ascii_uppercase()))?;
    if region_idx == 0 {
        return None;
    }
    let lang = lang_parts[..=region_idx].join("-");
    // Any parts between region and name belong to the region (e.g. en-US-...).
    let extra = &lang_parts[region_idx + 1..];
    let lang = if extra.is_empty() {
        lang
    } else {
        format!("{lang}-{}", extra.join("-"))
    };
    Some(format!(
        "Microsoft Server Speech Text to Speech Voice ({lang}, {name})"
    ))
}

pub fn ssml(text: &str, full_voice: &str, rate_pct: i32, pitch_hz: i32) -> String {
    format!(
        "<speak version='1.0' xmlns='http://www.w3.org/2001/10/synthesis' xml:lang='en-US'>\
         <voice name='{full_voice}'>\
         <prosody pitch='{pitch_hz:+}Hz' rate='{rate_pct:+}%' volume='+0%'>{}</prosody>\
         </voice></speak>",
        escape_ssml(text)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn voice_names() {
        assert_eq!(
            full_voice_name("ru-RU-SvetlanaNeural").as_deref(),
            Some("Microsoft Server Speech Text to Speech Voice (ru-RU, SvetlanaNeural)")
        );
        assert_eq!(
            full_voice_name("ru-RU-DmitryNeural").as_deref(),
            Some("Microsoft Server Speech Text to Speech Voice (ru-RU, DmitryNeural)")
        );
        assert_eq!(
            full_voice_name("uk-UA-PolinaNeural").as_deref(),
            Some("Microsoft Server Speech Text to Speech Voice (uk-UA, PolinaNeural)")
        );
        assert!(full_voice_name("irina").is_none());
        assert!(full_voice_name("").is_none());
    }

    #[test]
    fn chunking_keeps_sentences() {
        let text = "Первое предложение. Второе предложение! А это третье?";
        assert_eq!(chunk(text, 700), vec![text]);
        let many = chunk(&"Слово ".repeat(400), 100);
        assert!(many.len() > 1);
        assert!(many.iter().all(|c| c.chars().count() <= 100));
        assert!(chunk("   ", 100).is_empty());
    }

    #[test]
    fn ssml_escapes() {
        let s = ssml("a < b & \"c\"", "V", 10, -5);
        assert!(s.contains("a &lt; b &amp; &quot;c&quot;"));
        assert!(s.contains("pitch='-5Hz' rate='+10%'"));
    }
}
