use async_trait::async_trait;
use infinity_provider_protocol::{
    CompletionError, CompletionRequest, ModelEntry, ModelProvider, ModelStream, StreamChunk,
};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

/// Provider-side usage fields that cannot ride the upstream `Usage` struct
/// (which has only non-optional input/output/total/cached). A provider that
/// parses richer usage (e.g. reasoning tokens, cost) pushes one entry per
/// call into its `UsageExtraSink` just before yielding `StreamChunk::Final`;
/// `CountingProvider` drains the matching entry on `Final`.
///
/// Every field is `Option` with full fidelity: when an entry is present it
/// is authoritative for ALL token fields, so a field the provider did not
/// report stays `None` (persisted as SQL NULL) instead of being fabricated
/// from the upstream `Usage`'s zero defaults. Only when NO entry matches
/// the call (provider reported usage solely via upstream `Usage`) does
/// `CountingProvider` fall back to those reported values.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ProviderUsageExtra {
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub total_tokens: Option<u64>,
    pub cache_read_tokens: Option<u64>,
    pub cache_write_tokens: Option<u64>,
    pub reasoning_tokens: Option<u64>,
    pub cost: Option<f64>,
}

/// Maximum undrained entries held by a `UsageExtraSink` (all models
/// combined). Normal pairing drains each entry at `Final`; the bound only
/// guards against abandoned/undrained streams accumulating forever. On
/// overflow the oldest entry is evicted.
pub const MAX_USAGE_EXTRA_ENTRIES: usize = 64;

#[derive(Debug, Default)]
pub struct UsageExtraSink {
    pub(super) state: Mutex<SinkState>,
}

#[derive(Debug, Default)]
pub(super) struct SinkState {
    /// `(push sequence, model_id, extra)`, oldest first.
    pub(super) queue: VecDeque<(u64, String, ProviderUsageExtra)>,
    next_seq: u64,
}

impl UsageExtraSink {
    pub fn new() -> Self {
        Self::default()
    }

    /// Current push sequence. `CountingProvider` captures this when a call
    /// starts; only entries pushed after it may pair with that call, so an
    /// undrained leftover from an earlier call can never be stolen by a
    /// later same-model call (it is purged on sight instead).
    pub fn checkpoint(&self) -> u64 {
        self.state.lock().map(|g| g.next_seq).unwrap_or(0)
    }

    pub fn push(&self, model_id: &str, extra: ProviderUsageExtra) {
        if let Ok(mut guard) = self.state.lock() {
            let seq = guard.next_seq;
            guard.next_seq += 1;
            guard.queue.push_back((seq, model_id.to_string(), extra));
            while guard.queue.len() > MAX_USAGE_EXTRA_ENTRIES {
                guard.queue.pop_front();
            }
        }
    }

    /// Remove and return the oldest queued extra for `model_id` pushed
    /// at or after `after_seq` (a `checkpoint()` taken before the call
    /// started). Same-model entries pushed before `after_seq` are stale
    /// (left undrained by an earlier call) and are purged rather than
    /// paired. Returns `None` when no fresh entry exists.
    /// Limitation: concurrent calls to the same model may still cross-pair
    /// fresh extras (reasoning/cost only in effect, since main token
    /// fields are authoritative from the paired entry); global sums remain
    /// exact. Sequential stale pairing is prevented by the checkpoint.
    pub fn take_since(&self, model_id: &str, after_seq: u64) -> Option<ProviderUsageExtra> {
        let mut guard = self.state.lock().ok()?;
        let mut fresh_at = None;
        for (i, (seq, m, _)) in guard.queue.iter().enumerate() {
            if m == model_id && *seq >= after_seq {
                fresh_at = Some(i);
                break;
            }
        }
        // Purge stale same-model entries (before the checkpoint).
        let fresh = fresh_at.and_then(|idx| guard.queue.remove(idx).map(|(_, _, e)| e));
        guard
            .queue
            .retain(|(seq, m, _)| !(m == model_id && *seq < after_seq));
        fresh
    }
}

/// Per-thread accounting wrapper: `invoke_model` is called once per
/// completion round for the thread captured at resolve time, which makes
/// it the reliable seam for counting worker rounds and tokens into
/// `thread_scopes` AND for persisting per-call provider usage into
/// `message_usage` (all threads). (Counting in `resolve` itself would
/// undercount: the resolved model is cached per driver residency.
/// Counting from handle events undercounts too: late-attached handles do
/// not reliably receive CompletionStarted/CompletionFinished.)
///
/// Usage is queued at `StreamChunk::Final` — before upstream flushes
/// the assistant turn into `append_messages` — and persisted by
/// `append_messages` in the same transaction as that message insert
/// (see `Db::queue_pending_usage`). Queueing is in-memory and cannot
/// fail the stream, so a usage problem can never lose or delay the
/// assistant message. Calls whose final chunk carries no usage queue
/// nothing (never estimated).
/// Worker `thread_scopes` rounds/total accounting stays worker-only.
pub struct CountingProvider {
    pub(super) inner: Arc<dyn ModelProvider>,
    pub(super) db: crate::store::Db,
    pub(super) thread_id: String,
    pub(super) usage_sink: Option<Arc<UsageExtraSink>>,
    pub(super) is_worker: bool,
}

#[async_trait]
impl ModelProvider for CountingProvider {
    async fn list_models(
        &self,
    ) -> Result<Vec<ModelEntry>, Box<dyn std::error::Error + Send + Sync>> {
        self.inner.list_models().await
    }

    async fn invoke_model(
        &self,
        model_id: &str,
        request: CompletionRequest,
    ) -> Result<ModelStream, CompletionError> {
        if self.is_worker {
            let _ = self.db.add_child_usage(&self.thread_id, 1, 0);
        }
        // Checkpoint BEFORE the inner call starts polling: only sink
        // entries pushed during this call may pair with it. An undrained
        // entry from an earlier call (stale sequence) is purged by
        // `take_since`, never stolen by this same-model call.
        let checkpoint = self.usage_sink.as_ref().map(|s| s.checkpoint());
        let inner_stream = self.inner.invoke_model(model_id, request).await?;
        let db = self.db.clone();
        let tid = self.thread_id.clone();
        let model_id_owned = model_id.to_string();
        let sink = self.usage_sink.clone();
        let is_worker = self.is_worker;
        let stream = async_stream::stream! {
            let mut inner = inner_stream;
            while let Some(item) = futures_util::StreamExt::next(&mut inner).await {
                if let Ok(StreamChunk::Final(fin)) = &item {
                    if let Some(u) = fin.usage {
                        let extra = sink
                            .as_ref()
                            .and_then(|s| s.take_since(&model_id_owned, checkpoint.unwrap_or(0)));
                        if is_worker {
                            let worker_total = extra
                                .as_ref()
                                .and_then(|e| e.total_tokens)
                                .unwrap_or(u.total_tokens);
                            let _ = db.add_child_usage(&tid, 0, worker_total);
                        }
                        // Queue for the assistant message insert that owns
                        // the ord (same transaction as the message). The
                        // flush happens upstream after this Final chunk;
                        // queueing is in-memory and cannot fail the stream.
                        // Option fidelity: a matched sink entry is
                        // authoritative for every field — unreported fields
                        // stay None (SQL NULL), never the upstream Usage's
                        // zero defaults. With no entry (provider reported
                        // only via upstream Usage) those reported values
                        // are used as-is.
                        let rec = match &extra {
                            Some(e) => crate::store::NewMessageUsage {
                                model: model_id_owned.clone(),
                                input_tokens: e.input_tokens,
                                output_tokens: e.output_tokens,
                                cache_read_tokens: e.cache_read_tokens,
                                cache_write_tokens: e.cache_write_tokens,
                                reasoning_tokens: e.reasoning_tokens,
                                cost_usd: e.cost,
                                created_at: crate::store::now_unix() as f64,
                            },
                            None => crate::store::NewMessageUsage {
                                model: model_id_owned.clone(),
                                input_tokens: Some(u.input_tokens),
                                output_tokens: Some(u.output_tokens),
                                cache_read_tokens: Some(u.cached_input_tokens),
                                cache_write_tokens: None,
                                reasoning_tokens: None,
                                cost_usd: None,
                                created_at: crate::store::now_unix() as f64,
                            },
                        };
                        db.queue_pending_usage(&tid, rec);
                    }
                }
                yield item;
            }
        };
        Ok(Box::pin(stream))
    }
}
