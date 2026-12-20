-- The projection is passive. Only P2 may advance these attempts. No events
-- are enqueued and a user's definition which happened to reserve a seed ID
-- cannot acquire a historical run. A missing seed fails runs.def_id NOT NULL.
CREATE VIEW IF NOT EXISTS legacy_run_projection AS
SELECT w.run_id, coalesce(d.def_id, fallback.def_id) AS def_id, 1 AS def_version, w.title, 'step' AS mode,
       CASE w.status
           WHEN 'deployed' THEN 'succeeded'
           WHEN 'previewed' THEN 'succeeded'
           WHEN 'succeeded' THEN 'succeeded'
           WHEN 'failed' THEN 'failed'
           WHEN 'escalated' THEN 'escalated'
           WHEN 'cancelled' THEN 'cancelled'
           ELSE 'paused'
       END AS status,
       w.created_by, w.created_at, w.updated_at,
       CASE WHEN w.status IN ('deployed','previewed','succeeded','failed','escalated','cancelled')
            THEN w.updated_at END AS finished_at
FROM workflow_runs w LEFT JOIN workflow_def_versions d
  ON d.def_id='legacy-' || w.kind AND d.version=1 AND w.template_version=1
  AND d.status IN ('published','archived')
  AND d.checksum=CASE w.kind
      WHEN 'app' THEN '4501b2f0496ae470fab926d0a513706cf968f0733f13bac7058715fab447801f'
      WHEN 'service' THEN '02e454be2312a642d8609415df80d4bf6872b544a8d8f0ebe1d164f08d598ae5'
  END
LEFT JOIN workflow_def_versions fallback
  ON d.def_id IS NULL AND fallback.def_id='ember-p2-' || w.kind
  AND fallback.version=1 AND w.template_version=1
  AND fallback.status IN ('published','archived')
  AND fallback.checksum=CASE w.kind
      WHEN 'app' THEN '6abeeca425775d5f6e0c14f40d456e839c4d10bda2bc0280f16181b4a7f7bab2'
      WHEN 'service' THEN 'e433643ef04119adcdc1664f6a1b5368d60477b54449d924e9ad457a3f0733c3'
  END;

CREATE VIEW IF NOT EXISTS legacy_stage_projection AS
SELECT s.run_id, r.def_id, r.def_version, s.stage_key AS node_key,
       'main' AS branch_id, 1 AS attempt,
       CASE s.status
           WHEN 'done' THEN 'succeeded'
           WHEN 'failed' THEN 'failed'
           WHEN 'running' THEN 'awaiting_continue'
           WHEN 'pending' THEN 'ready'
           WHEN 'cancelled' THEN 'cancelled'
           WHEN 'skipped' THEN 'skipped'
       END AS status,
       CASE s.status WHEN 'done' THEN 'approved' WHEN 'failed' THEN 'rejected' END AS port,
       CASE WHEN s.status IN ('done','failed','running') THEN s.created_at END AS started_at,
       CASE WHEN s.status IN ('done','failed','cancelled','skipped') THEN s.updated_at END AS finished_at
FROM workflow_stages s LEFT JOIN workflow_runs w ON w.run_id=s.run_id
LEFT JOIN runs r ON r.run_id=w.run_id
 AND s.template_version=r.def_version;

-- A one-to-one extension avoids rebuilding the entire live run FK tree.
-- A legacy actor is never treated as an authenticated T05 role.
CREATE TABLE IF NOT EXISTS run_artifacts (
    run_id TEXT PRIMARY KEY NOT NULL REFERENCES runs(run_id),
    artifact_revision TEXT NOT NULL,
    artifact_manifest_json TEXT,
    artifact_source TEXT,
    artifact_snapshot TEXT,
    node_key TEXT,
    branch_id TEXT NOT NULL DEFAULT 'main',
    attempt INTEGER NOT NULL DEFAULT 1,
    role TEXT,
    updated_at INTEGER NOT NULL,
    FOREIGN KEY (run_id,node_key,branch_id,attempt)
        REFERENCES node_runs(run_id,node_key,branch_id,attempt)
);

CREATE VIEW IF NOT EXISTS legacy_artifact_projection AS
SELECT w.run_id, w.artifact_revision, w.artifact_manifest_json,
       w.artifact_source, w.artifact_snapshot, b.node_key, w.updated_at
FROM workflow_runs w LEFT JOIN node_runs b ON b.run_id=w.run_id
 AND b.node_key='build' AND b.branch_id='main' AND b.attempt=1
WHERE w.artifact_revision IS NOT NULL;

-- Distinguish a direct replay from a genuine run ID collision. Ordinary
-- migration runs also have the outer schema_migrations transaction.
CREATE TEMP TABLE migration_0017_first AS
SELECT 1 WHERE NOT EXISTS (
    SELECT 1 FROM pragma_table_info('workflow_evidence') WHERE name='node_key'
);

INSERT INTO runs(run_id,def_id,def_version,title,mode,status,created_by,created_at,updated_at,finished_at)
SELECT * FROM legacy_run_projection WHERE EXISTS (SELECT 1 FROM migration_0017_first);
INSERT INTO node_runs(run_id,def_id,def_version,node_key,branch_id,attempt,status,port,started_at,finished_at)
SELECT * FROM legacy_stage_projection WHERE EXISTS (SELECT 1 FROM migration_0017_first);
INSERT INTO run_artifacts(run_id,artifact_revision,artifact_manifest_json,artifact_source,artifact_snapshot,node_key,updated_at)
SELECT * FROM legacy_artifact_projection WHERE EXISTS (SELECT 1 FROM migration_0017_first);

-- Reject orphan history, even if a graph run happens to use the same ID.
CREATE TEMP TABLE migration_0017_guard (valid INTEGER CHECK(valid=1));
INSERT INTO migration_0017_guard
SELECT NOT EXISTS (
    SELECT 1 FROM workflow_evidence e WHERE NOT EXISTS (SELECT 1 FROM workflow_runs w WHERE w.run_id=e.run_id)
    UNION ALL
    SELECT 1 FROM workflow_approvals a WHERE NOT EXISTS (SELECT 1 FROM workflow_runs w WHERE w.run_id=a.run_id)
) FROM migration_0017_first;
DROP TABLE migration_0017_guard;
DROP TABLE migration_0017_first;

ALTER TABLE workflow_evidence RENAME TO workflow_evidence_0016;
CREATE TABLE workflow_evidence (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    run_id TEXT NOT NULL REFERENCES runs(run_id),
    stage_key TEXT NOT NULL,
    kind TEXT NOT NULL,
    status TEXT NOT NULL,
    revision_hash TEXT NOT NULL,
    actor TEXT NOT NULL DEFAULT '',
    command TEXT NOT NULL DEFAULT '',
    exit_code INTEGER,
    log_path TEXT,
    log_hash TEXT,
    summary TEXT NOT NULL DEFAULT '',
    created_at INTEGER NOT NULL,
    node_key TEXT NOT NULL,
    branch_id TEXT NOT NULL DEFAULT 'main',
    attempt INTEGER NOT NULL DEFAULT 1,
    role TEXT,
    FOREIGN KEY (run_id,node_key,branch_id,attempt)
        REFERENCES node_runs(run_id,node_key,branch_id,attempt)
);
-- On direct replay the original columns take precedence over the appended
-- aliases. Preserve all IDs, including references from rework and external actions.
INSERT INTO workflow_evidence
SELECT id,run_id,stage_key,kind,status,revision_hash,actor,command,exit_code,
       log_path,log_hash,summary,created_at,node_key,branch_id,attempt,role
FROM (SELECT *,stage_key AS node_key,'main' AS branch_id,1 AS attempt,NULL AS role
      FROM workflow_evidence_0016);
UPDATE sqlite_sequence SET seq=max(seq,coalesce(
    (SELECT seq FROM sqlite_sequence WHERE name='workflow_evidence_0016'),0))
WHERE name='workflow_evidence';
DROP TABLE workflow_evidence_0016;
CREATE INDEX idx_workflow_evidence_run_id ON workflow_evidence(run_id);
CREATE INDEX idx_evidence_revision ON workflow_evidence(run_id,revision_hash,kind,id);

ALTER TABLE workflow_approvals RENAME TO workflow_approvals_0016;
CREATE TABLE workflow_approvals (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    run_id TEXT NOT NULL REFERENCES runs(run_id),
    stage_key TEXT NOT NULL DEFAULT 'approve',
    action TEXT NOT NULL,
    revision_hash TEXT NOT NULL,
    approver TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    node_key TEXT NOT NULL,
    branch_id TEXT NOT NULL DEFAULT 'main',
    attempt INTEGER NOT NULL DEFAULT 1,
    role TEXT,
    FOREIGN KEY (run_id,node_key,branch_id,attempt)
        REFERENCES node_runs(run_id,node_key,branch_id,attempt)
);
INSERT INTO workflow_approvals
SELECT id,run_id,stage_key,action,revision_hash,approver,created_at,node_key,branch_id,attempt,role
FROM (SELECT *,stage_key AS node_key,'main' AS branch_id,1 AS attempt,NULL AS role
      FROM workflow_approvals_0016);
UPDATE sqlite_sequence SET seq=max(seq,coalesce(
    (SELECT seq FROM sqlite_sequence WHERE name='workflow_approvals_0016'),0))
WHERE name='workflow_approvals';
DROP TABLE workflow_approvals_0016;
CREATE INDEX idx_workflow_approvals_run_action ON workflow_approvals(run_id,action);

-- P2 remains the writer for one release. Triggers participate in the same
-- transaction as the caller, so failed legacy writes cannot leak a projection.
CREATE TRIGGER IF NOT EXISTS legacy_run_insert AFTER INSERT ON workflow_runs
BEGIN
    INSERT INTO runs(run_id,def_id,def_version,title,mode,status,created_by,created_at,updated_at,finished_at)
    SELECT * FROM legacy_run_projection WHERE run_id=NEW.run_id;
    INSERT INTO run_artifacts(run_id,artifact_revision,artifact_manifest_json,artifact_source,artifact_snapshot,node_key,updated_at)
    SELECT * FROM legacy_artifact_projection WHERE run_id=NEW.run_id;
END;
CREATE TRIGGER IF NOT EXISTS legacy_run_update AFTER UPDATE ON workflow_runs
BEGIN
    UPDATE runs SET (status,updated_at,finished_at)=(
        SELECT status,updated_at,finished_at FROM legacy_run_projection WHERE run_id=NEW.run_id
    ) WHERE run_id=NEW.run_id;
END;
CREATE TRIGGER IF NOT EXISTS legacy_artifact_update
AFTER UPDATE OF artifact_revision,artifact_manifest_json,artifact_source,artifact_snapshot ON workflow_runs
BEGIN
    DELETE FROM run_artifacts WHERE run_id=NEW.run_id;
    INSERT INTO run_artifacts(run_id,artifact_revision,artifact_manifest_json,artifact_source,artifact_snapshot,node_key,updated_at)
    SELECT * FROM legacy_artifact_projection WHERE run_id=NEW.run_id;
END;
CREATE TRIGGER IF NOT EXISTS legacy_stage_insert AFTER INSERT ON workflow_stages
BEGIN
    INSERT INTO node_runs(run_id,def_id,def_version,node_key,branch_id,attempt,status,port,started_at,finished_at)
    SELECT * FROM legacy_stage_projection WHERE run_id=NEW.run_id AND node_key=NEW.stage_key;
    UPDATE run_artifacts SET node_key='build' WHERE run_id=NEW.run_id AND NEW.stage_key='build';
END;
CREATE TRIGGER IF NOT EXISTS legacy_stage_update AFTER UPDATE OF status ON workflow_stages
BEGIN
    UPDATE node_runs SET (status,port,started_at,finished_at)=(
        SELECT status,port,started_at,finished_at FROM legacy_stage_projection
        WHERE run_id=NEW.run_id AND node_key=NEW.stage_key
    ) WHERE run_id=NEW.run_id AND node_key=NEW.stage_key AND branch_id='main' AND attempt=1;
END;
