//! Provider registry, per-round model selection (`ModelSource`), and the
//! deterministic scripted provider used for offline tests and the P0
//! restart-and-resume proof.

pub mod openrouter;
pub mod registry;
pub mod scripted;
mod scripted_stream;
pub mod stream;
pub mod usage;

pub const FAKE_PROVIDER_ID: &str = "scripted";
pub const OPENROUTER_PROVIDER_ID: &str = "openrouter";

pub use registry::{DynamicModelSource, ModelSelection, ProviderInfo, ProviderRegistry};
pub use scripted::{
    RecordedRequest, ScriptedProvider, CHILD_SEED_MARKER, SCRIPTED_MODEL_ID,
    SHUTDOWN_REPORT_MARKER, SPAWN_SUCCESS_MARKER, TOOL_CALL_BUDGET_MARKER, WORKER_READ_ONLY_MARKER,
};
pub use usage::{CountingProvider, ProviderUsageExtra, UsageExtraSink, MAX_USAGE_EXTRA_ENTRIES};

#[cfg(test)]
mod tests;
