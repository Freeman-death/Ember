#[derive(Default)]
pub(crate) struct ToolAccumulator {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) arguments: String,
}

/// Provider-reported usage parsed from one streamed chunk's `usage` object.
/// Every field is `Option`: a field the provider did not report stays
/// `None` (stored as SQL NULL downstream) — never estimated. Returns
/// `None` when the chunk carries no (non-null) `usage` object.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ParsedUsage {
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub total_tokens: Option<u64>,
    pub cache_read_tokens: Option<u64>,
    pub cache_write_tokens: Option<u64>,
    pub reasoning_tokens: Option<u64>,
    pub cost: Option<f64>,
}

pub fn parse_usage_chunk(value: &serde_json::Value) -> Option<ParsedUsage> {
    let u = value.get("usage")?;
    if u.is_null() {
        return None;
    }
    let num = |v: &serde_json::Value| v.as_u64();
    let details = u.get("prompt_tokens_details");
    let cache_write = details
        .and_then(|d| d.get("cache_write_tokens"))
        .or_else(|| details.and_then(|d| d.get("cache_creation_tokens")));
    Some(ParsedUsage {
        input_tokens: u.get("prompt_tokens").and_then(num),
        output_tokens: u.get("completion_tokens").and_then(num),
        total_tokens: u.get("total_tokens").and_then(num),
        cache_read_tokens: details.and_then(|d| d.get("cached_tokens")).and_then(num),
        cache_write_tokens: cache_write.and_then(num),
        reasoning_tokens: u
            .get("completion_tokens_details")
            .and_then(|d| d.get("reasoning_tokens"))
            .and_then(num),
        cost: u
            .get("cost")
            .or_else(|| u.get("total_cost"))
            .and_then(|v| v.as_f64()),
    })
}
