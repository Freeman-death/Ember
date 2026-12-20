-- Existing definition IDs belong to their authors, including IDs with no
-- versions. Capture eligible seeds before creating any permanent rows.
CREATE TEMP TABLE migration_0008_seeds AS
WITH seeds(def_id, name, description, checksum) AS (
    VALUES
        ('legacy-app', 'Legacy App', 'Legacy app stages as a workflow definition.',
         '4501b2f0496ae470fab926d0a513706cf968f0733f13bac7058715fab447801f'),
        ('legacy-service', 'Legacy Service', 'Legacy service stages as a workflow definition.',
         '02e454be2312a642d8609415df80d4bf6872b544a8d8f0ebe1d164f08d598ae5')
)
SELECT seed.*, unixepoch() AS created_at
FROM seeds AS seed
WHERE NOT EXISTS (
    SELECT 1 FROM workflow_defs AS existing WHERE existing.def_id = seed.def_id
);

INSERT INTO workflow_defs (def_id, name, description, created_at)
SELECT def_id, name, description, created_at FROM temp.migration_0008_seeds;

INSERT INTO workflow_def_versions (def_id, version, status, created_at, published_at, checksum)
SELECT def_id, 1, 'published', created_at, created_at, checksum
FROM temp.migration_0008_seeds;

-- Keep the order and stage keys of workflow::stage_template.
CREATE TEMP TABLE migration_0008_stages AS
WITH stages(ordinal, app_key, app_label, service_key, service_label) AS (
    VALUES
        (1, 'design', 'Design', 'brief', 'Brief'),
        (2, 'build', 'Build', 'build', 'Build'),
        (3, 'test', 'Test', 'test', 'Test'),
        (4, 'review', 'Review', 'review', 'Review'),
        (5, 'approve', 'Approve', 'approve', 'Approve'),
        (6, 'staging_deploy', 'Staging deploy', 'private_preview', 'Private preview')
)
SELECT seed.def_id,
       stage.ordinal,
       CASE seed.def_id WHEN 'legacy-app' THEN stage.app_key ELSE stage.service_key END AS node_key,
       CASE seed.def_id WHEN 'legacy-app' THEN stage.app_label ELSE stage.service_label END AS label
FROM temp.migration_0008_seeds AS seed
CROSS JOIN stages AS stage;

INSERT INTO workflow_nodes (def_id, version, node_key, kind, label, config_json)
SELECT def_id, 1, 'start', 'start', 'Start', '{}' FROM temp.migration_0008_seeds
UNION ALL
SELECT def_id, 1, 'succeeded', 'end', 'Succeeded', '{"outcome":"succeeded"}'
FROM temp.migration_0008_seeds
UNION ALL
SELECT def_id, 1, 'failed', 'end', 'Failed', '{"outcome":"failed"}'
FROM temp.migration_0008_seeds
UNION ALL
SELECT def_id, 1, node_key, 'gate', label, json_object('prompt', 'Confirm completion of stage: ' || label)
FROM temp.migration_0008_stages;

INSERT INTO workflow_edges (def_id, version, edge_id, from_node, from_port, to_node)
SELECT def_id, 1, 'start-ok', 'start', 'ok', node_key
FROM temp.migration_0008_stages
WHERE ordinal = 1
UNION ALL
SELECT stage.def_id, 1, stage.node_key || '-approved', stage.node_key, 'approved',
       coalesce(next_stage.node_key, 'succeeded')
FROM temp.migration_0008_stages AS stage
LEFT JOIN temp.migration_0008_stages AS next_stage
    ON next_stage.def_id = stage.def_id AND next_stage.ordinal = stage.ordinal + 1
UNION ALL
SELECT def_id, 1, node_key || '-rejected', node_key, 'rejected', 'failed'
FROM temp.migration_0008_stages;

DROP TABLE temp.migration_0008_stages;
DROP TABLE temp.migration_0008_seeds;
