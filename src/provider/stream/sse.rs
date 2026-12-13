//! Incremental Server-Sent Events parser for the OpenRouter chat
//! completions stream: bytes in, one JSON value per `data:` line out.

use infinity_provider_protocol::{CompletionError, ErrorClass};

const MAX_LINE: usize = 1024 * 1024;

pub(crate) struct SseParser {
    buffer: Vec<u8>,
}

impl SseParser {
    pub(crate) fn new() -> Self {
        Self { buffer: Vec::new() }
    }

    /// Only scan new bytes. Decode once LF completes the UTF-8 line.
    pub(crate) fn push(&mut self, chunk: &[u8]) -> Result<Vec<serde_json::Value>, CompletionError> {
        let mut values = Vec::new();
        for part in chunk.split_inclusive(|&byte| byte == b'\n') {
            let bytes = part.strip_suffix(b"\n").unwrap_or(part);
            if bytes.len() > MAX_LINE - self.buffer.len() {
                return Err(CompletionError::provider(
                    ErrorClass::Fatal,
                    "OpenRouter stream line too long",
                ));
            }
            self.buffer.extend_from_slice(bytes);
            if bytes.len() != part.len() {
                let line = std::str::from_utf8(&self.buffer).map_err(|_| {
                    CompletionError::provider(
                        ErrorClass::Fatal,
                        "Invalid UTF-8 in OpenRouter stream",
                    )
                })?;
                if let Some(value) = parse_sse_data_line(line.trim()) {
                    values.push(value);
                }
                self.buffer.clear();
            }
        }
        Ok(values)
    }

    pub(crate) fn finish(self) -> Result<(), CompletionError> {
        if !self.buffer.is_empty() {
            return Err(CompletionError::provider(
                ErrorClass::Transient,
                "Incomplete OpenRouter stream line",
            ));
        }
        Ok(())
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unicode_survives_every_stream_split() {
        let data = concat!(
            ": ping\r\n\n",
            "data: {\"content\":\"café🔥\",\"reasoning\":\"東京\"}\r\n",
            "data: {\"tool_calls\":[{\"function\":{\"arguments\":\"مرحبا🔥\"}}]}\n",
            "data: [DONE]\r\n"
        )
        .as_bytes();
        let expected = SseParser::new().push(data).unwrap();
        assert_eq!(expected.len(), 2);
        for i in 0..=data.len() {
            let mut parser = SseParser::new();
            let mut values = parser.push(&data[..i]).unwrap();
            values.extend(parser.push(&data[i..]).unwrap());
            assert_eq!(values, expected, "split at {i}");
        }
        let mut parser = SseParser::new();
        assert_eq!(
            data.chunks(1)
                .flat_map(|c| parser.push(c).unwrap())
                .collect::<Vec<_>>(),
            expected
        );
    }

    #[test]
    fn invalid_or_incomplete_stream_never_finalizes() {
        let mut parser = SseParser::new();
        let err = parser
            .push(b"data: {\"arguments\":\"secret\xff\"}\n")
            .unwrap_err();
        assert!(!err.to_string().contains("secret"));
        let mut parser = SseParser::new();
        parser.push(b"data: \xc3").unwrap();
        assert!(parser.finish().is_err());
        let mut parser = SseParser::new();
        parser.push(&vec![b'x'; MAX_LINE]).unwrap();
        assert!(parser.push(b"x").is_err());
        assert_eq!(parser.buffer.len(), MAX_LINE);
    }
}
