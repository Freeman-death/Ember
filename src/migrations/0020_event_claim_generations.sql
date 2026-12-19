-- Retain the last generation between leases, including same-second reclaims.
-- Existing 0019 claims have no receipt. Reclaim will issue their first one.
CREATE TABLE IF NOT EXISTS event_claim_generations (
    event_id INTEGER PRIMARY KEY REFERENCES events(id) ON DELETE CASCADE,
    generation INTEGER NOT NULL CHECK(typeof(generation)='integer' AND generation>0)
);
