//! Event dispatcher (T01 slice 3): the loop that consumes the
//! slice-2 event store. It claims due events in batches, runs the
//! registered handler for each event's `kind` with bounded
//! concurrency, and applies the outcome back to the store:
//!
//! * [`HandlerOutcome::Done`] → [`Db::complete_event`]
//! * [`HandlerOutcome::Retry`] → [`Db::retry_event`] at
//!   `now + after_secs` (or at the store backoff
//!   `min(2^attempts × 5s, 10min)` when `after_secs == 0`); at
//!   `max_attempts` the row dead-letters instead of re-pending.
//! * [`HandlerOutcome::Fail`] → [`Db::fail_event`] (terminal).
//! * handler `Err` → retry at the store backoff with the error as
//!   `last_error` (transient until attempts run out).
//! * no handler registered for the kind → `fail_event` with a
//!   "no handler registered" `last_error`.
//!
//! Global pause stops claims. A single run-pause snapshot filters due
//! keys before the batch limit. Paused rows stay pending without writes.
//! A mid-tick resume therefore cannot rotate a run's order (#24).
//!
//! A tick is one drain pass: reclaim expired leases, then claim up
//! to `claim_limit` due events and process that batch. Because
//! claimed rows sit under a lease while the batch drains, the
//! lease should comfortably exceed a tick's duration; a crashed
//! claim is recovered by the next tick's reclaim (at-least-once,
//! handlers are idempotent per T01 D3). The daemon process, its
//! signal handling, and the control socket are slice 4+; [`run`]
//! here is only the polling loop those will drive.

use crate::store::{
    configured_event_lease_secs, event_retry_available_at, Db, EventRecord, SqliteStoreError,
    EVENT_STATUS_DEAD,
};
use async_trait::async_trait;
use futures_util::stream::{self, StreamExt};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;

/// Default handler concurrency (`EMBER_DISPATCH_CONCURRENCY`).
pub const DEFAULT_DISPATCH_CONCURRENCY: usize = 4;
/// Default events claimed per tick.
pub const DEFAULT_CLAIM_LIMIT: usize = 32;

/// What a handler decided for one event.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HandlerOutcome {
    /// A bounded worker owns this lease and acknowledges after publication.
    Deferred,
    Done,
    /// Retry after `after_secs` (0 = store backoff); `reason` becomes
    /// the row's `last_error`.
    Retry {
        after_secs: u64,
        reason: String,
    },
    /// Permanent failure: `last_error` set, row terminally `failed`.
    Fail(String),
}

/// Context handed to handlers. Slice 3 carries just the store; the
/// slice-4 daemon enriches it (run state, shutdown, …).
#[derive(Clone)]
pub struct DaemonCtx {
    pub db: Db,
}

/// A handler for one or more event kinds. Implementations must be
/// idempotent (T01 D3): a crashed claim is redelivered after its
/// lease expires, so "already done" must be checked first.
#[async_trait]
pub trait EventHandler: Send + Sync {
    fn kinds(&self) -> &[&'static str];
    async fn handle(
        &self,
        ev: &EventRecord,
        ctx: &DaemonCtx,
    ) -> Result<HandlerOutcome, Box<dyn std::error::Error + Send + Sync>>;
}

/// `kind` → handler registry. Registering a second handler for a
/// kind replaces the first.
#[derive(Default)]
pub struct HandlerRegistry {
    by_kind: HashMap<String, Arc<dyn EventHandler>>,
}

impl HandlerRegistry {
    pub fn new() -> Self {
        HandlerRegistry {
            by_kind: HashMap::new(),
        }
    }

    pub fn register(&mut self, handler: &Arc<dyn EventHandler>) -> &mut Self {
        for kind in handler.kinds() {
            self.by_kind
                .insert((*kind).to_string(), Arc::clone(handler));
        }
        self
    }

    pub fn get(&self, kind: &str) -> Option<Arc<dyn EventHandler>> {
        self.by_kind.get(kind).map(Arc::clone)
    }

    pub fn len(&self) -> usize {
        self.by_kind.len()
    }

    pub fn is_empty(&self) -> bool {
        self.by_kind.is_empty()
    }
}

/// Pure parse of `EMBER_DISPATCH_CONCURRENCY` (default 4): a missing,
/// unparsable, or non-positive value falls back to the default.
pub fn dispatch_concurrency_setting(value: Option<&str>) -> usize {
    value
        .and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|v| *v > 0)
        .unwrap_or(DEFAULT_DISPATCH_CONCURRENCY)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DispatcherConfig {
    /// Max handlers running at once in one tick.
    pub concurrency: usize,
    /// Lease stamped on claimed events (`EMBER_EVENT_LEASE_SECS`).
    pub lease_secs: i64,
    /// Max events claimed per tick.
    pub claim_limit: usize,
    /// Sleep between ticks in [`Dispatcher::run`].
    pub poll_interval: Duration,
}

impl Default for DispatcherConfig {
    fn default() -> Self {
        DispatcherConfig {
            concurrency: DEFAULT_DISPATCH_CONCURRENCY,
            lease_secs: crate::store::DEFAULT_EVENT_LEASE_SECS,
            claim_limit: DEFAULT_CLAIM_LIMIT,
            poll_interval: Duration::from_millis(250),
        }
    }
}

impl DispatcherConfig {
    /// Card env config: `EMBER_DISPATCH_CONCURRENCY` (4) and
    /// `EMBER_EVENT_LEASE_SECS` (300).
    pub fn from_env() -> Self {
        DispatcherConfig {
            concurrency: dispatch_concurrency_setting(
                std::env::var("EMBER_DISPATCH_CONCURRENCY").ok().as_deref(),
            ),
            lease_secs: configured_event_lease_secs(),
            ..Self::default()
        }
    }
}

/// What one tick did. For compatibility, claimed includes skipped pause candidates;
/// a row superseded mid-tick (e.g. its lease reclaimed by another
/// claim) counts in `claimed` but in no outcome bucket.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DispatchReport {
    pub reclaimed: usize,
    pub claimed: usize,
    pub skipped_paused: usize,
    pub completed: usize,
    pub retried: usize,
    pub dead_lettered: usize,
    pub failed: usize,
    /// Claimed events whose durable state transition failed.
    pub transition_errors: usize,
    /// Claimed events whose lease/state changed before acknowledgement.
    pub superseded: usize,
    /// Events handed to a separate worker for acknowledgement later.
    pub deferred: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Applied {
    Done,
    Retried,
    Dead,
    Failed,
}

enum ApplyOutcome {
    Applied(Applied),
    Superseded,
    Deferred,
}

pub struct Dispatcher {
    /// Best-effort claim preparation result for the daemon startup log.
    pub(crate) claim_prewarmed: bool,
    db: Db,
    registry: HandlerRegistry,
    config: DispatcherConfig,
}

impl Dispatcher {
    /// Build a dispatcher. Zero/negative config values are clamped
    /// to sane minimums (concurrency/claim_limit/lease ≥ 1) so a
    /// misconfiguration can never stall or spin the loop.
    pub fn new(db: Db, registry: HandlerRegistry, mut config: DispatcherConfig) -> Self {
        config.concurrency = config.concurrency.max(1);
        config.claim_limit = config.claim_limit.max(1);
        config.lease_secs = config.lease_secs.max(1);
        Dispatcher {
            claim_prewarmed: crate::store::events::prewarm_claim(&db),
            db,
            registry,
            config,
        }
    }

    pub fn config(&self) -> &DispatcherConfig {
        &self.config
    }

    /// Reclaim leases, then dispatch one batch against a single soft-pause
    /// snapshot. Changes after the snapshot apply to the next tick.
    pub async fn tick(&self, now: i64) -> Result<DispatchReport, SqliteStoreError> {
        let mut report = DispatchReport {
            reclaimed: self.db.reclaim_expired_leases(now)?,
            ..DispatchReport::default()
        };
        if self.db.is_global_paused()? {
            return Ok(report);
        }
        let paused_runs: HashSet<String> = self.db.paused_runs()?.into_iter().collect();
        let limit = self.config.claim_limit;
        let lease = self.config.lease_secs;
        let (to_dispatch, skipped) = if paused_runs.is_empty() {
            (self.db.claim_batch(limit, now, lease)?, 0)
        } else {
            self.db
                .claim_eligible(limit, now, lease, |run| run_paused(run, &paused_runs))?
        };
        report.skipped_paused = skipped;
        report.claimed = to_dispatch.len() + skipped;
        let ctx = DaemonCtx {
            db: self.db.clone(),
        };
        let db = self.db.clone();
        let registry = &self.registry;
        let results = stream::iter(to_dispatch)
            .map(|ev| {
                let handler = registry.get(&ev.kind);
                let db = db.clone();
                let ctx = ctx.clone();
                async move { handle_and_apply(&db, handler, &ev, &ctx, now).await }
            })
            .buffer_unordered(self.config.concurrency)
            .collect::<Vec<_>>()
            .await;
        for result in results {
            match result {
                Err(_) => report.transition_errors += 1,
                Ok(ApplyOutcome::Superseded) => report.superseded += 1,
                Ok(ApplyOutcome::Deferred) => report.deferred += 1,
                Ok(ApplyOutcome::Applied(applied)) => match applied {
                    Applied::Done => report.completed += 1,
                    Applied::Retried => report.retried += 1,
                    Applied::Dead => report.dead_lettered += 1,
                    Applied::Failed => report.failed += 1,
                },
            }
        }
        Ok(report)
    }

    /// Poll ticks until `shutdown` flips true (or its sender drops).
    /// Store errors are swallowed and retried next poll — a
    /// transient failure must not kill the loop; the slice-4 daemon
    /// owns logging/shutdown policy around this.
    pub async fn run(&self, mut shutdown: watch::Receiver<bool>) {
        loop {
            if *shutdown.borrow() {
                break;
            }
            let _ = self.tick(crate::store::now_unix()).await;
            if self.config.poll_interval.is_zero() {
                continue;
            }
            tokio::select! {
                _ = tokio::time::sleep(self.config.poll_interval) => {}
                changed = shutdown.changed() => {
                    if changed.is_err() || *shutdown.borrow() {
                        break;
                    }
                }
            }
        }
    }
}

fn run_paused(run: Option<&str>, paused: &HashSet<String>) -> bool {
    run.is_some_and(|id| paused.contains(id))
}

/// Run one event's handler (if any) and apply the outcome.
/// `None` means the row was superseded before the transition fired.
async fn handle_and_apply(
    db: &Db,
    handler: Option<Arc<dyn EventHandler>>,
    ev: &EventRecord,
    ctx: &DaemonCtx,
    now: i64,
) -> Result<ApplyOutcome, SqliteStoreError> {
    let Some(handler) = handler else {
        return db
            .fail_event(
                ev.id,
                &format!("no handler registered for kind '{}'", ev.kind),
            )
            .map(|updated| {
                if updated {
                    ApplyOutcome::Applied(Applied::Failed)
                } else {
                    ApplyOutcome::Superseded
                }
            });
    };
    match handler.handle(ev, ctx).await {
        Ok(HandlerOutcome::Deferred) => Ok(ApplyOutcome::Deferred),
        Ok(HandlerOutcome::Done) => db.complete_event(ev.id, now).map(|updated| {
            if updated {
                ApplyOutcome::Applied(Applied::Done)
            } else {
                ApplyOutcome::Superseded
            }
        }),
        Ok(HandlerOutcome::Retry { after_secs, reason }) => {
            let available_at = if after_secs > 0 {
                now.saturating_add(after_secs as i64)
            } else {
                event_retry_available_at(now, ev.attempts + 1)
            };
            apply_retry(db, ev, &reason, available_at)
        }
        Ok(HandlerOutcome::Fail(reason)) => db.fail_event(ev.id, &reason).map(|updated| {
            if updated {
                ApplyOutcome::Applied(Applied::Failed)
            } else {
                ApplyOutcome::Superseded
            }
        }),
        Err(e) => apply_retry(
            db,
            ev,
            &e.to_string(),
            event_retry_available_at(now, ev.attempts + 1),
        ),
    }
}

fn apply_retry(
    db: &Db,
    ev: &EventRecord,
    reason: &str,
    available_at: i64,
) -> Result<ApplyOutcome, SqliteStoreError> {
    if !db.retry_event(ev.id, reason, available_at)? {
        return Ok(ApplyOutcome::Superseded);
    }
    Ok(ApplyOutcome::Applied(match db.get_event(ev.id)? {
        Some(row) if row.status == EVENT_STATUS_DEAD => Applied::Dead,
        _ => Applied::Retried,
    }))
}

#[cfg(test)]
mod tests;
