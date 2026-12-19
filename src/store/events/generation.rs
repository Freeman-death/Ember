use super::{EventRecord, SqliteStoreError};
use rusqlite::{params, Connection, Transaction};

/// Receipt for one delivery. Ordinary reads never grant settlement rights.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EventClaim {
    pub(crate) id: i64,
    pub(crate) generation: i64,
}

impl EventClaim {
    pub(crate) fn issue(tx: &Transaction<'_>, id: i64) -> Result<Self, SqliteStoreError> {
        // Independent stores can allocate the same event ID. Start at a
        // random positive offset, leaving 62 bits of increment headroom.
        let generation = tx
            .prepare_cached(
                "INSERT INTO event_claim_generations(event_id,generation) VALUES(?1,1+(random() & 4611686018427387903))
              ON CONFLICT(event_id) DO UPDATE SET generation=generation+1 RETURNING generation",
            )?
            .query_row([id], |row| row.get(0))?;
        Ok(Self { id, generation })
    }

    pub(crate) fn current(self, conn: &Connection) -> Result<bool, SqliteStoreError> {
        Ok(conn.query_row("SELECT EXISTS (SELECT 1 FROM events e JOIN event_claim_generations g ON g.event_id=e.id
            WHERE e.id=?1 AND e.status='claimed' AND g.generation=?2)",params![self.id,self.generation],|r|r.get(0))?)
    }
}

impl EventRecord {
    /// Only rows returned by a successful claim have a nonzero generation.
    pub fn claim(&self) -> EventClaim {
        self.receipt
    }
}

pub(super) fn stamp(
    tx: &Transaction<'_>,
    rows: &mut [EventRecord],
) -> Result<(), SqliteStoreError> {
    for row in rows {
        row.receipt = EventClaim::issue(tx, row.id)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use crate::store::{Db, NewEvent};

    fn fixture() -> (tempfile::TempDir, Db, Db) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fixture.db");
        let a = Db::open(&path).unwrap();
        let b = Db::open(&path).unwrap();
        a.enqueue_event(&NewEvent::new(None, "probe", "{}", "id", 100))
            .unwrap();
        (dir, a, b)
    }

    #[test]
    fn same_second_and_expired_handoffs_fence_every_stale_transition() {
        let (dir, a, b) = fixture();
        let old = a.claim_batch(1, 100, 5).unwrap()[0].claim();
        assert!(a.release_claimed_event(old).unwrap());
        let next = b.claim_eligible(1, 100, 5, |_| false).unwrap().0[0].claim();
        assert_ne!(old, next);
        assert!(!a.complete_event(old, 100).unwrap());
        assert_eq!(a.reclaim_expired_leases(104).unwrap(), 0);
        assert_eq!(a.reclaim_expired_leases(105).unwrap(), 1);
        assert!(!b.complete_event(next, 105).unwrap());
        let fresh = a.claim_batch(1, 105, 5).unwrap()[0].claim();
        for receipt in [old, next, b.get_event(old.id).unwrap().unwrap().claim()] {
            assert!(!b.retry_event(receipt, "stale", 107).unwrap());
            assert!(!b.complete_event(receipt, 106).unwrap());
            assert!(!b.fail_event(receipt, "stale").unwrap());
            assert!(!b.release_claimed_event(receipt).unwrap());
        }
        drop(a);
        drop(b);
        let db = Db::open(&dir.path().join("fixture.db")).unwrap();
        let row = db.get_event(old.id).unwrap().unwrap();
        assert_eq!(row.attempts, 0);
        assert_eq!(row.last_error, None);
        // Expiry without actual reclaim leaves the current receipt valid.
        assert!(db.complete_event(fresh, 111).unwrap());
        assert!(!db.retry_event(fresh, "late", 112).unwrap());
    }

    #[test]
    fn generation_failure_rolls_back_both_claim_paths_and_legacy_intent() {
        let (_dir, a, b) = fixture();
        a.lock()
            .unwrap()
            .execute_batch(
                "CREATE TRIGGER abort_generation BEFORE INSERT ON event_claim_generations
          BEGIN SELECT RAISE(ABORT,'fault'); END;",
            )
            .unwrap();
        assert!(a.claim_batch(1, 100, 10).is_err());
        assert!(a.claim_eligible(1, 100, 10, |_| false).is_err());
        let mut called = false;
        assert!(a
            .dispatch_legacy_command("status", "r", |_, _| -> Result<(), ()> {
                called = true;
                Ok(())
            })
            .is_err());
        assert!(!called);
        assert_eq!(
            b.lock()
                .unwrap()
                .query_row("SELECT count(*) FROM events", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            1
        );
        b.lock()
            .unwrap()
            .execute_batch("DROP TRIGGER abort_generation")
            .unwrap();
        assert_eq!(b.claim_batch(1, 100, 10).unwrap().len(), 1);
    }

    #[test]
    fn equal_row_ids_in_independent_stores_do_not_authorize_settlement() {
        let (_first, a, _a2) = fixture();
        let (_second, b, _b2) = fixture();
        let receipt = a.claim_batch(1, 100, 5).unwrap()[0].claim();
        let other = b.claim_batch(1, 100, 5).unwrap()[0].claim();
        assert_eq!(receipt.id, other.id);
        assert!(!b.complete_event(receipt, 101).unwrap());
        assert!(b.complete_event(other, 101).unwrap());
    }

    #[test]
    fn genuine_concurrent_settlement_has_one_winner() {
        let (_dir, a, b) = fixture();
        let receipt = a.claim_batch(1, 100, 5).unwrap()[0].claim();
        let barrier = std::sync::Barrier::new(2);
        std::thread::scope(|scope| {
            let complete = scope.spawn(|| {
                barrier.wait();
                a.complete_event(receipt, 101).unwrap()
            });
            barrier.wait();
            let retry = b.retry_event(receipt, "race", 111).unwrap();
            assert_ne!(complete.join().unwrap(), retry);
        });
    }

    #[test]
    fn legacy_submitter_cannot_acknowledge_a_new_delivery() {
        let (_dir, a, b) = fixture();
        let mut calls = 0;
        let result = a.dispatch_legacy_command("test", "r", |_, _| {
            calls += 1;
            let prior:i64=b.lock().unwrap().query_row(
                "SELECT generation FROM event_claim_generations JOIN events ON events.id=event_id WHERE kind='user.command'",
                [],|r|r.get(0)).unwrap();
            assert_eq!(b.reclaim_expired_leases(i64::MAX).unwrap(), 1);
            let claimed = b.claim_batch(2, crate::store::now_unix(), 1).unwrap();
            assert!(claimed
                .iter()
                .any(|row| row.kind == "user.command" && row.claim().generation == prior+1));
            Ok::<_, ()>(())
        });
        assert!(result.is_err());
        assert_eq!(calls, 1);
    }
}
