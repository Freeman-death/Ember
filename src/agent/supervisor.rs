use crate::config::BudgetConfig;
use crate::store::{now_unix, Db};
use infinity_agent_core::system::local::ThreadHandle;
use infinity_agent_core::system::AgentEvent;
use infinity_agent_core::ThreadId;
use std::collections::HashMap;
use std::sync::TryLockError;
use std::time::{Duration, Instant};

use super::budget::child_budget_exceeded;
use super::children::stop_child_on_system;
use super::SystemSlot;

struct ChildTrack {
    handle: ThreadHandle,
    rounds: u64,
    total_tokens: u64,
    spawned_at: i64,
}

/// Budget supervisor: runs for the process lifetime (spawned as a local
/// task at the end of `Session::start`; exits when the system slot is
/// emptied by `shutdown`). Every 50ms it attaches to each open child of
/// the root, drains available events as a fallback counter, reads the
/// authoritative rounds/tokens/tool-call counters from the DB scope each
/// tick (CountingProvider increments rounds/tokens at invoke time; the
/// tool gate increments tool calls), and stops any child over its budget
/// via [`stop_child_on_system`]. Persisted counters survive restart, so a
/// resumed child continues against the same budget. The replay snapshot
/// at attach is deliberately not counted.
// The slot guard is held across awaits in attach/stop below on purpose:
// the slot is the sole owner of the !Clone system, and all access is
// serialized on the local runtime thread.
#[allow(clippy::await_holding_lock)]
pub(super) async fn supervisor_loop(
    system_slot: SystemSlot,
    db: Db,
    root_id: String,
    budget: BudgetConfig,
) {
    let mut trackers: HashMap<String, ChildTrack> = HashMap::new();
    // Tick by wall clock + yield, NOT by tokio sleep: a child whose rounds
    // return instantly (scripted provider, or a fast local model) can keep
    // the current-thread runtime from ever parking, and tokio's timer only
    // advances on park — a sleep-based supervisor would starve exactly when
    // it is needed most. `yield_now` keeps this task cycling with the child
    // drivers; the 50ms gate below uses `Instant`, immune to timer starvation.
    let mut next_tick = Instant::now();
    loop {
        tokio::task::yield_now().await;
        let now = Instant::now();
        if now < next_tick {
            continue;
        }
        next_tick = now + Duration::from_millis(50);
        // Exit once shutdown has taken the system out of the slot.
        match system_slot.try_lock() {
            Ok(guard) => {
                if guard.is_none() {
                    return;
                }
            }
            Err(TryLockError::WouldBlock) => continue,
            Err(TryLockError::Poisoned(_)) => return,
        }
        let open = match db.open_children_of_root(&root_id) {
            Ok(ids) => ids,
            Err(_) => continue,
        };
        trackers.retain(|id, _| open.contains(id));
        for child_id in &open {
            let scope = db.thread_scope(child_id).ok().flatten();
            let spawned_at = scope
                .as_ref()
                .map(|s| s.spawned_at)
                .filter(|t| *t > 0)
                .unwrap_or_else(|| {
                    trackers
                        .get(child_id)
                        .map(|t| t.spawned_at)
                        .unwrap_or_else(now_unix)
                });
            let tool_calls = scope.as_ref().map(|s| s.tool_calls).unwrap_or(0);
            let db_rounds = scope.as_ref().map(|s| s.rounds).unwrap_or(0);
            let db_tokens = scope.as_ref().map(|s| s.total_tokens).unwrap_or(0);
            let parent_id = scope
                .as_ref()
                .and_then(|s| s.parent_thread_id.clone())
                .or_else(|| db.thread_parent(child_id).ok().flatten())
                .unwrap_or_else(|| root_id.clone());
            if !trackers.contains_key(child_id) {
                let attached = {
                    match system_slot.try_lock() {
                        Ok(guard) => match guard.as_ref() {
                            Some(system) => {
                                system
                                    .thread_handle(&ThreadId::from(child_id.clone()))
                                    .await
                            }
                            None => return,
                        },
                        Err(TryLockError::WouldBlock) => continue,
                        Err(TryLockError::Poisoned(_)) => return,
                    }
                };
                let handle = match attached {
                    Ok(Some(h)) => h,
                    _ => continue,
                };
                let seed_rounds = scope.as_ref().map(|s| s.rounds).unwrap_or(0);
                let seed_tokens = scope.as_ref().map(|s| s.total_tokens).unwrap_or(0);
                trackers.insert(
                    child_id.clone(),
                    ChildTrack {
                        handle,
                        rounds: seed_rounds,
                        total_tokens: seed_tokens,
                        spawned_at,
                    },
                );
            }
            // Drain available events (short-timeout recv is cancel-safe:
            // `ThreadHandle::recv` is a tokio mpsc recv, see
            // `drive_until_quiet`). Count only CompletionFinished.
            // The drain is BOUNDED per tick: a fast-looping child produces
            // events continuously, and an unbounded drain would chase them
            // forever without ever reaching the budget check below.
            let mut channel_closed = false;
            if let Some(track) = trackers.get_mut(child_id) {
                let mut drained: u32 = 0;
                loop {
                    if drained >= 128 {
                        break;
                    }
                    drained += 1;
                    match tokio::time::timeout(Duration::from_millis(1), track.handle.recv()).await
                    {
                        Ok(Some(AgentEvent::CompletionFinished { usage })) => {
                            track.rounds = track.rounds.saturating_add(1);
                            if let Some(u) = usage {
                                track.total_tokens =
                                    track.total_tokens.saturating_add(u.total_tokens);
                            }
                        }
                        Ok(Some(_)) => {}
                        Ok(None) => {
                            channel_closed = true;
                            break;
                        }
                        Err(_) => break,
                    }
                }
            }
            // Rounds and tokens are counted authoritatively by
            // CountingProvider at invoke time and persisted into
            // thread_scopes; event-tracked counts are only fallbacks.
            let (tracked_rounds, tracked_tokens) = trackers
                .get(child_id)
                .map(|track| (track.rounds, track.total_tokens))
                .unwrap_or((0, 0));
            let rounds = db_rounds.max(tracked_rounds);
            let total_tokens = db_tokens.max(tracked_tokens);
            let elapsed_secs = now_unix().saturating_sub(spawned_at);
            if let Some(reason) =
                child_budget_exceeded(rounds, total_tokens, tool_calls, elapsed_secs, &budget)
            {
                match system_slot.try_lock() {
                    Ok(guard) => {
                        if let Some(system) = guard.as_ref() {
                            let _ =
                                stop_child_on_system(system, &db, &parent_id, child_id, &reason)
                                    .await;
                        }
                    }
                    Err(TryLockError::WouldBlock) => {}
                    Err(TryLockError::Poisoned(_)) => return,
                }
                trackers.remove(child_id);
            } else if channel_closed {
                trackers.remove(child_id);
            }
        }
    }
}
