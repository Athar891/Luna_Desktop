use crate::ollama;
use std::path::Path;

pub struct DocumentText {
    pub text: String,
    pub page_count: Option<usize>,
    pub word_count: usize,
}

pub fn extract(path: &Path) -> Result<DocumentText, String> {
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("").to_lowercase();
    let text = match ext.as_str() {
        "pdf" => pdf_extract::extract_text(path).map_err(|e| e.to_string())?,
        "txt" | "md" => std::fs::read_to_string(path).map_err(|e| e.to_string())?,
        other => return Err(format!("Unsupported file type: .{other} (try .pdf, .txt or .md)")),
    };
    let word_count = text.split_whitespace().count();
    // pdf-extract doesn't surface page metadata through its simple API — estimate
    // from word count (~500 words/page) rather than pull in a second PDF parser just for this.
    let page_count = if ext == "pdf" { Some((word_count / 500).max(1)) } else { None };
    Ok(DocumentText { text, page_count, word_count })
}

/// Splits on paragraph boundaries where possible, keeping each chunk under `max_chars`.
fn chunk_text(text: &str, max_chars: usize) -> Vec<String> {
    let mut chunks = Vec::new();
    let mut current = String::new();
    for para in text.split("\n\n") {
        if current.len() + para.len() + 2 > max_chars && !current.is_empty() {
            chunks.push(std::mem::take(&mut current));
        }
        if para.len() > max_chars {
            // A single oversized paragraph: hard-split it.
            for slice in para.as_bytes().chunks(max_chars) {
                chunks.push(String::from_utf8_lossy(slice).to_string());
            }
            continue;
        }
        if !current.is_empty() {
            current.push_str("\n\n");
        }
        current.push_str(para);
    }
    if !current.is_empty() {
        chunks.push(current);
    }
    chunks
}

const CHUNK_CHARS: usize = 8000;

/// Summarizes `text`, streaming the final answer through the same chat events the
/// regular chat pipeline uses. Long documents go through a map (per-chunk, silent)
/// then reduce (streamed) pass; short ones are summarized directly.
pub async fn summarize(
    client: &reqwest::Client,
    window: &tauri::Window,
    sid: &str,
    text: &str,
    model: &str,
) -> anyhow::Result<String> {
    if text.len() <= CHUNK_CHARS {
        let prompt = format!("Summarize the following document for the user in a short, clear paragraph:\n\n{text}");
        return ollama::chat_stream(client, model, vec![ollama::ChatMessage { role: "user".into(), content: prompt }], window, sid).await;
    }

    let chunks = chunk_text(text, CHUNK_CHARS);
    let mut partials = Vec::with_capacity(chunks.len());
    for chunk in &chunks {
        let prompt = format!("Summarize this excerpt from a longer document in 2-3 sentences, focusing on key facts:\n\n{chunk}");
        partials.push(ollama::generate(client, model, &prompt).await?);
    }

    let combined = partials.join("\n\n");
    let final_prompt =
        format!("Combine these partial summaries of one document into a single coherent summary for the user, 4-6 sentences:\n\n{combined}");
    ollama::chat_stream(client, model, vec![ollama::ChatMessage { role: "user".into(), content: final_prompt }], window, sid).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunk_text_respects_paragraph_boundaries() {
        let text = "para one\n\npara two\n\npara three";
        let chunks = chunk_text(text, 15);
        assert!(chunks.iter().all(|c| c.len() <= 20));
        assert!(chunks.join(" ").contains("para one"));
        assert!(chunks.join(" ").contains("para three"));
    }

    #[test]
    fn chunk_text_single_short_doc_is_one_chunk() {
        let chunks = chunk_text("short document", CHUNK_CHARS);
        assert_eq!(chunks.len(), 1);
    }
}
