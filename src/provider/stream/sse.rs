//! Incremental Server-Sent Events parser for the OpenRouter chat
//! completions stream: bytes in, one JSON value per `data:` line out.

pub(crate) struct SseParser {
    buffer: String,
}

impl SseParser {
    pub(crate) fn new() -> Self {
        Self {
            buffer: String::new(),
        }
    }

    /// Feed one HTTP chunk; returns the payloads of every complete
    /// `data:` line it completes (blank/comment lines, `[DONE]`, and
    /// unparseable JSON are skipped, exactly as the inline loop did).
    pub(crate) fn push(&mut self, chunk: &[u8]) -> Vec<serde_json::Value> {
        self.buffer.push_str(&String::from_utf8_lossy(chunk));
        let mut values = Vec::new();
        while let Some(idx) = self.buffer.find('\n') {
            let line: String = self
                .buffer
                .drain(..=idx)
                .collect::<String>()
                .trim()
                .to_string();
            if let Some(value) = parse_sse_data_line(&line) {
                values.push(value);
            }
        }
        values
    }
}

fn parse_sse_data_line(line: &str) -> Option<serde_json::Value> {
    if line.is_empty() || line.starts_with(':') {
        return None;
    }
    let data = line.strip_prefix("data:")?.trim();
    if data == "[DONE]" {
        return None;
    }
    serde_json::from_str(data).ok()
}
