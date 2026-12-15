use crate::config::{AppConfig, BudgetConfig};
use crate::store::{now_unix, Db};
use crate::tools::subagent::StopChildRequest;
use infinity_agent_core::system::local::ThreadHandle;
use infinity_agent_core::system::AgentEvent;
use infinity_agent_core::ThreadId;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, TryLockError};
use std::time::{Duration, Instant};

use super::budget::child_budget_exceeded;
use super::children::{reconcile_children_on_startup, stop_child_on_system};
use super::SystemSlot;

struct ChildTrack {
    handle: ThreadHandle,
    rounds: u64,
    total_tokens: u64,
    spawned_at: i64,
}

// Slot guard is held across `thread_handle().await` on the single-threaded LocalSet (same invariant as `supervisor_loop`).
#[allow(clippy::await_holding_lock)]
async fn ensure_child_tracker(
    system_slot: &SystemSlot,
    trackers: &mut HashMap<String, ChildTrack>,
    child_id: &str,
    scope: Option<&crate::store::ThreadScope>,
    spawned_at: i64,
) -> Option<()> {
    if trackers.contains_key(child_id) {
        return Some(());
    }
    let attached = match system_slot.try_lock() {
        Ok(guard) => match guard.as_ref() {
            Some(system) => {
                system
                    .thread_handle(&ThreadId::from(child_id.to_string()))
                    .await
            }
            None => return None,
        },
        Err(TryLockError::WouldBlock) => return Some(()),
        Err(TryLockError::Poisoned(_)) => return None,
    };
    let Ok(Some(handle)) = attached else {
        return Some(());
    };
    let seed_rounds = scope.map(|s| s.rounds).unwrap_or(0);
    let seed_tokens = scope.map(|s| s.total_tokens).unwrap_or(0);
    trackers.insert(
        child_id.to_string(),
        ChildTrack {
            handle,
            rounds: seed_rounds,
            total_tokens: seed_tokens,
            spawned_at,
        },
    );
    Some(())
}

async fn drain_child_events(track: &mut ChildTrack) -> bool {
    // Drain available events (short-timeout recv is cancel-safe:
    // `ThreadHandle::recv` is a tokio mpsc recv, see
    // `drive_until_quiet`). Count only CompletionFinished.
    // The drain is BOUNDED per tick: a fast-looping child produces
    // events continuously, and an unbounded drain would chase them
    // forever without ever reaching the budget check below.
    let mut channel_closed = false;
    let mut drained: u32 = 0;
    loop {
        if drained >= 128 {
            break;
        }
        drained += 1;
        match tokio::time::timeout(Duration::from_millis(1), track.handle.recv()).await {
            Ok(Some(AgentEvent::CompletionFinished { usage })) => {
                track.rounds = track.rounds.saturating_add(1);
                if let Some(u) = usage {
                    track.total_tokens = track.total_tokens.saturating_add(u.total_tokens);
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
    channel_closed
}

#[allow(clippy::await_holding_lock)]
async fn check_one_child(
    system_slot: &SystemSlot,
    db: &Db,
    root_id: &str,
    budget: &BudgetConfig,
    trackers: &mut HashMap<String, ChildTrack>,
    child_id: &str,
) -> bool {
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
        .unwrap_or_else(|| root_id.to_string());
    if ensure_child_tracker(system_slot, trackers, child_id, scope.as_ref(), spawned_at)
        .await
        .is_none()
    {
        return false;
    }
    let channel_closed = if let Some(track) = trackers.get_mut(child_id) {
        drain_child_events(track).await
    } else {
        false
    };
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
        child_budget_exceeded(rounds, total_tokens, tool_calls, elapsed_secs, budget)
    {
        match system_slot.try_lock() {
            Ok(guard) => {
                if let Some(system) = guard.as_ref() {
                    let _ = stop_child_on_system(system, db, &parent_id, child_id, &reason).await;
                }
            }
            Err(TryLockError::WouldBlock) => {}
            Err(TryLockError::Poisoned(_)) => return false,
        }
        trackers.remove(child_id);
    } else if channel_closed {
        trackers.remove(child_id);
    }
    true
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
    active_root: Arc<Mutex<String>>,
    budget: BudgetConfig,
) {
    let mut trackers: HashMap<String, ChildTrack> = HashMap::new();
    let mut root_id = String::new();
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
        let Ok(root) = active_root.lock() else {
            return;
        };
        if *root != root_id {
            trackers.clear();
            root_id.clone_from(&root);
        }
        drop(root);
        let Ok(open) = db.open_children_of_root(&root_id) else {
            continue;
        };
        trackers.retain(|id, _| open.contains(id));
        for child_id in &open {
            if !check_one_child(
                &system_slot,
                &db,
                &root_id,
                &budget,
                &mut trackers,
                child_id,
            )
            .await
            {
                return;
            }
        }
    }
}

#[allow(clippy::await_holding_lock)]
pub(super) fn spawn_stop_child_control_task(
    system_slot: SystemSlot,
    mut stop_rx: tokio::sync::mpsc::UnboundedReceiver<StopChildRequest>,
) {
    // Stop-child control task (T00 Q7): owns interrupt delivery
    // on the !Send system for the process lifetime. The slot
    // guard is held across the interrupt awaits on purpose (sole
    // owner of the system; other slot users use try_lock)
    // — the same discipline the former in-tool spawn_local had.
    tokio::task::spawn_local(async move {
        while let Some(req) = stop_rx.recv().await {
            let present = {
                let guard = match system_slot.lock() {
                    Ok(guard) => guard,
                    Err(poisoned) => poisoned.into_inner(),
                };
                match guard.as_ref() {
                    Some(system) => {
                        let tid = ThreadId::from(req.thread_id.clone());
                        if let Ok(Some(handle)) = system.thread_handle(&tid).await {
                            let _ = handle
                                .send_user_text("interrupt: stop requested by parent")
                                .await;
                        }
                        true
                    }
                    None => false,
                }
            };
            let _ = req.reply.send(present);
        }
    });
}

#[allow(clippy::await_holding_lock)]
pub(super) async fn finalize_session_startup(
    system_slot: &SystemSlot,
    db: &Db,
    config: &AppConfig,
    active_root: Arc<Mutex<String>>,
    stop_rx: tokio::sync::mpsc::UnboundedReceiver<StopChildRequest>,
) {
    // Restart reconciliation (P1 T6): children left open by a previous
    // process are stopped with a synthesized parent report, and
    // closed children whose report was lost in the crash get it
    // redelivered — exactly once across repeated restarts. The slot
    // guard is held across the awaits on purpose (sole owner of the
    // !Clone system; supervisor not spawned yet, so no contention).
    let root_id = active_root
        .lock()
        .ok()
        .map(|root| root.clone())
        .unwrap_or_default();
    if let Ok(guard) = system_slot.lock() {
        if let Some(system) = guard.as_ref() {
            if let Err(e) = reconcile_children_on_startup(system, db, &root_id).await {
                eprintln!("[restart] child reconciliation failed: {e}");
            }
        }
    }
    // Budget supervisor for the process lifetime. `spawn_local` (not
    // `spawn`): `LaunchingSystem` is !Send (Rc registry), and the
    // router itself is already a local task, so Session::start
    // already requires a LocalSet context.
    let slot = system_slot.clone();
    let db_clone = db.clone();
    let budget = config.budget.clone();
    tokio::task::spawn_local(async move {
        supervisor_loop(slot, db_clone, active_root, budget).await;
    });
    spawn_stop_child_control_task(system_slot.clone(), stop_rx);
}
