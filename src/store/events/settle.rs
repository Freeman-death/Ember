use super::{Db, EventClaim, SqliteStoreError};
use rusqlite::params;

pub(crate) enum RetryState {
    Superseded,
    Pending,
    Dead,
    Unknown,
}

impl Db {
    /// `claimed -> done`: stamps `done_at=now` and clears the lease.
    /// Returns true iff the event was `claimed` by this generation.
    pub fn complete_event(&self, claim: EventClaim, now: i64) -> Result<bool, SqliteStoreError> {
        let conn = self.lock()?;
        let n = conn
            .prepare_cached(
                "UPDATE events SET status='done', done_at=?2, claimed_at=NULL, lease_until=NULL \
             WHERE id=?1 AND status='claimed' AND EXISTS (
                 SELECT 1 FROM event_claim_generations WHERE event_id=?1 AND generation=?3)",
            )?
            .execute(params![claim.id, now, claim.generation])?;
        Ok(n == 1)
    }

    /// `claimed -> pending` (or `-> dead` once the incremented
    /// attempts reach `max_attempts`): records `last_error`, sets
    /// `available_at` to the caller-supplied retry time (typically
    /// [`super::event_retry_available_at`]), and clears the lease. On the
    /// dead transition `available_at` is left unchanged — dead rows
    /// are never claimed again regardless. Returns true iff the
    /// event was `claimed` by this generation.
    pub fn retry_event(
        &self,
        claim: EventClaim,
        error: &str,
        available_at: i64,
    ) -> Result<bool, SqliteStoreError> {
        let conn = self.lock()?;
        Self::retry_on(&conn, claim, error, available_at)
    }

    /// Inspect after triggers run and before a competing worker can claim the
    /// retry. Preserve the write even when decoding the resulting row fails.
    pub(crate) fn retry_and_inspect(
        &self,
        event: &super::EventRecord,
        error: &str,
        available_at: i64,
    ) -> Result<RetryState, SqliteStoreError> {
        let mut conn = self.lock()?;
        let tx = conn.transaction()?;
        let claim = event.claim();
        if !Self::retry_on(&tx, claim, error, available_at)? {
            return Ok(RetryState::Superseded);
        }
        let outcome = match Self::get_event_on(&tx, claim.id) {
            Ok(Some(row)) if Some(row.attempts) == event.attempts.checked_add(1) => {
                match row.status.as_str() {
                    super::EVENT_STATUS_PENDING => RetryState::Pending,
                    super::EVENT_STATUS_DEAD => RetryState::Dead,
                    _ => RetryState::Unknown,
                }
            }
            _ => RetryState::Unknown,
        };
        tx.commit()?;
        Ok(outcome)
    }

    fn retry_on(
        conn: &rusqlite::Connection,
        claim: EventClaim,
        error: &str,
        available_at: i64,
    ) -> Result<bool, SqliteStoreError> {
        let n = conn
            .prepare_cached(
                "UPDATE events SET \
             status=CASE WHEN attempts+1>=max_attempts THEN 'dead' ELSE 'pending' END, \
             attempts=attempts+1, last_error=?2, \
             available_at=CASE WHEN attempts+1>=max_attempts THEN available_at ELSE ?3 END, \
             claimed_at=NULL, lease_until=NULL \
             WHERE id=?1 AND status='claimed' AND EXISTS (
                 SELECT 1 FROM event_claim_generations WHERE event_id=?1 AND generation=?4)",
            )?
            .execute(params![claim.id, error, available_at, claim.generation])?;
        Ok(n == 1)
    }

    /// `claimed -> failed`: a handler's permanent (non-retryable)
    /// failure. Records `last_error`, counts the attempt, and clears
    /// the lease. `failed` is terminal, like `dead`, but means "not
    /// retryable" rather than "retries exhausted". Returns true iff
    /// the event was `claimed` by this generation.
    pub fn fail_event(&self, claim: EventClaim, error: &str) -> Result<bool, SqliteStoreError> {
        let conn = self.lock()?;
        let n = conn
            .prepare_cached(
                "UPDATE events SET status='failed', attempts=attempts+1, last_error=?2, \
             claimed_at=NULL, lease_until=NULL \
             WHERE id=?1 AND status='claimed' AND EXISTS (
                 SELECT 1 FROM event_claim_generations WHERE event_id=?1 AND generation=?3)",
            )?
            .execute(params![claim.id, error, claim.generation])?;
        Ok(n == 1)
    }

    /// `claimed -> pending` with the lease cleared and attempts /
    /// `available_at` unchanged: hands a claimed event back untouched
    /// (the dispatcher uses this for its pause skip, so a paused
    /// run's events stay `pending`). Returns true iff the event was
    /// `claimed`.
    pub fn release_claimed_event(&self, claim: EventClaim) -> Result<bool, SqliteStoreError> {
        let conn = self.lock()?;
        let n = conn
            .prepare_cached(
                "UPDATE events SET status='pending', claimed_at=NULL, lease_until=NULL \
             WHERE id=?1 AND status='claimed' AND EXISTS (
                 SELECT 1 FROM event_claim_generations WHERE event_id=?1 AND generation=?2)",
            )?
            .execute(params![claim.id, claim.generation])?;
        Ok(n == 1)
    }
}
