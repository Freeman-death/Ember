-- A manifest hash identifies content, not a particular snapshot. Keep old
-- decisions readable, but never reactivate them when a hash is seen again.
-- The P2 projection deletes and reinserts run_artifacts, so anchor to runs.
CREATE TABLE IF NOT EXISTS run_artifact_epochs (
    run_id TEXT PRIMARY KEY NOT NULL REFERENCES runs(run_id),
    generation INTEGER NOT NULL CHECK (generation > 0),
    evidence_floor INTEGER NOT NULL,
    approval_floor INTEGER NOT NULL
);

-- Preserve the decisions on existing snapshots during upgrade and repair.
INSERT INTO run_artifact_epochs(run_id,generation,evidence_floor,approval_floor)
SELECT run_id,1,0,0 FROM run_artifacts WHERE true
ON CONFLICT(run_id) DO NOTHING;

-- Both decision IDs use AUTOINCREMENT. SQLite serializes writers, so the
-- high-water marks in the snapshot transaction exclude every earlier row.
CREATE VIEW IF NOT EXISTS artifact_decision_floors AS
SELECT coalesce((SELECT seq FROM sqlite_sequence WHERE name='workflow_evidence'),0) AS evidence_floor,
       coalesce((SELECT seq FROM sqlite_sequence WHERE name='workflow_approvals'),0) AS approval_floor;

CREATE TRIGGER IF NOT EXISTS artifact_epoch_insert AFTER INSERT ON run_artifacts
BEGIN
    INSERT INTO run_artifact_epochs(run_id,generation,evidence_floor,approval_floor)
    SELECT NEW.run_id,1,evidence_floor,approval_floor FROM artifact_decision_floors WHERE true
    ON CONFLICT(run_id) DO UPDATE SET generation=generation+1,
        evidence_floor=excluded.evidence_floor,approval_floor=excluded.approval_floor;
END;

CREATE TRIGGER IF NOT EXISTS artifact_epoch_update AFTER UPDATE OF artifact_revision ON run_artifacts
BEGIN
    UPDATE run_artifact_epochs SET generation=generation+1,
        (evidence_floor,approval_floor)=(SELECT * FROM artifact_decision_floors)
    WHERE run_id=NEW.run_id;
END;

CREATE INDEX IF NOT EXISTS idx_evidence_attempt_kind
    ON workflow_evidence(run_id,node_key,branch_id,attempt,kind,id);
CREATE INDEX IF NOT EXISTS idx_approval_attempt_action
    ON workflow_approvals(run_id,node_key,branch_id,attempt,action,id);
