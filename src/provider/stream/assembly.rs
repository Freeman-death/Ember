use infinity_provider_protocol::{CompletionError, ErrorClass};

pub(crate) fn truncate(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_string()
    } else {
        format!("{}…", s.chars().take(n).collect::<String>())
    }
}

pub(crate) fn classify_status(status: reqwest::StatusCode, body: &str) -> CompletionError {
    let msg = format!("OpenRouter HTTP {status}: {}", truncate(body, 400));
    let lower = body.to_lowercase();
    if status.as_u16() == 429 {
        CompletionError::provider(ErrorClass::Throttled, msg)
    } else if status.as_u16() >= 500 {
        CompletionError::provider(ErrorClass::Transient, msg)
    } else if status.as_u16() == 400
        && (lower.contains("context") || lower.contains("too long") || lower.contains("max tokens"))
    {
        CompletionError::provider(ErrorClass::ContextOverflow, msg)
    } else {
        CompletionError::provider(ErrorClass::Fatal, msg)
    }
}
