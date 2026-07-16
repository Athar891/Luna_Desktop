//! One-shot text-to-speech for the Settings voice preview.
//!
//! Uses `POST /v1/audio/speech` with `gpt-4o-mini-tts` — all ten Realtime voices are available
//! on this endpoint (verified against the live docs, 2026-07), so the preview genuinely plays
//! the voice a Live Share session will use without spinning up a Realtime session. Response
//! format `pcm` is raw 24 kHz mono little-endian PCM16 — exactly what
//! `audio_io::output::AudioPlayback::enqueue_pcm16_24k` consumes.

const SPEECH_URL: &str = "https://api.openai.com/v1/audio/speech";
const SPEECH_MODEL: &str = "gpt-4o-mini-tts";

/// Synthesizes `text` in `voice`, returning 24 kHz mono PCM16. Buffered, not streamed — the
/// preview sentence is a few seconds of audio and cancellation is handled by the caller simply
/// not playing a stale result (generation check), the same latest-wins shape used everywhere.
pub async fn synthesize_preview(client: &reqwest::Client, api_key: &str, voice: &str, text: &str) -> Result<Vec<i16>, String> {
    if !super::is_supported_voice(voice) {
        return Err(format!("\"{voice}\" is not a supported Live Share voice."));
    }

    let response = client
        .post(SPEECH_URL)
        .bearer_auth(api_key)
        .json(&serde_json::json!({
            "model": SPEECH_MODEL,
            "voice": voice,
            "input": text,
            "response_format": "pcm"
        }))
        .send()
        .await
        .map_err(|e| format!("Couldn't reach OpenAI: {e}"))?;

    if !response.status().is_success() {
        // Status only — the body may echo request content and must not surface into logs.
        return Err(format!("OpenAI speech request failed (HTTP {}).", response.status().as_u16()));
    }

    let bytes = response.bytes().await.map_err(|e| format!("Couldn't read speech audio: {e}"))?;
    Ok(pcm_bytes_to_i16(&bytes))
}

/// Little-endian PCM16 bytes → samples. A trailing odd byte (truncated stream) is dropped
/// rather than misread as a sample.
fn pcm_bytes_to_i16(bytes: &[u8]) -> Vec<i16> {
    bytes.chunks_exact(2).map(|pair| i16::from_le_bytes([pair[0], pair[1]])).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pcm_bytes_decode_little_endian() {
        let bytes = [0x01, 0x00, 0xFF, 0x7F, 0x00, 0x80];
        assert_eq!(pcm_bytes_to_i16(&bytes), vec![1, i16::MAX, i16::MIN]);
    }

    #[test]
    fn trailing_odd_byte_is_dropped() {
        assert_eq!(pcm_bytes_to_i16(&[0x01, 0x00, 0xAB]), vec![1]);
    }

    #[tokio::test]
    async fn unsupported_voice_is_rejected_before_any_network_call() {
        let client = reqwest::Client::new();
        let err = synthesize_preview(&client, "sk-test", "hal9000", "hello").await.unwrap_err();
        assert!(err.contains("not a supported"), "{err}");
    }
}
