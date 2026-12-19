//! Deterministic, exhaustive small ranges. The loop index identifies each case.
use ember::agent::budget::{check_budget, child_budget_exceeded};
use ember::config::BudgetConfig;
use ember::store::{Db, EnqueueResult, NewEvent};

#[test]
fn budget_caps_accept_equality_and_zero_disables_each_cap() {
    for limit in 0..=32_u64 {
        let b = BudgetConfig {
            max_rounds_per_turn: limit,
            max_total_tokens_per_turn: limit,
            child_max_rounds: limit,
            child_max_total_tokens: limit,
            child_max_tool_calls: limit,
            child_timeout_secs: limit as i64,
            ..Default::default()
        };
        for value in [limit.saturating_sub(1), limit, limit + 1] {
            let over = limit != 0 && value > limit;
            assert_eq!(check_budget(value as usize, 0, &b).is_err(), over);
            assert_eq!(check_budget(0, value, &b).is_err(), over);
            for [r, t, c, s] in [
                [value, 0, 0, 0],
                [0, value, 0, 0],
                [0, 0, value, 0],
                [0, 0, 0, value],
            ] {
                assert_eq!(
                    child_budget_exceeded(r, t, c, s as i64, &b).is_some(),
                    over,
                    "limit={limit} value={value}"
                );
            }
        }
    }
}

#[test]
fn reclaim_does_not_consume_retry_budget_and_dead_rows_remain_deduplicated() {
    for cap in 1..=6 {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("events.db");
        let mut db = Db::open(&path).unwrap();
        let mut event = NewEvent::new(None, "fixture", "{}", "one", 1);
        event.max_attempts = Some(cap);
        let EnqueueResult::Inserted(id) = db.enqueue_event(&event).unwrap() else {
            panic!("fresh event")
        };
        for attempt in 1..=cap {
            let now = attempt * 10;
            assert_eq!(db.claim_batch(1, now, 2).unwrap()[0].id, id);
            assert_eq!(db.reclaim_expired_leases(now + 1).unwrap(), 0);
            assert_eq!(db.reclaim_expired_leases(now + 2).unwrap(), 1);
            let row = db.claim_batch(1, now + 2, 3).unwrap().remove(0);
            assert_eq!(row.attempts, attempt - 1);
            assert!(db.retry_event(row.claim(), "fixture", now + 10).unwrap());
            assert!(!db.retry_event(row.claim(), "duplicate", now + 10).unwrap());
            drop(db);
            db = Db::open(&path).unwrap();
            let row = db.get_event(id).unwrap().unwrap();
            assert_eq!(row.attempts, attempt);
            assert_eq!(row.status, if attempt == cap { "dead" } else { "pending" });
            assert!(matches!(
                db.enqueue_event(&event).unwrap(),
                EnqueueResult::Duplicate
            ));
        }
        assert!(db.claim_batch(1, 100, 2).unwrap().is_empty());
    }
}
