-- Equality predicates can use these indexes without scanning settled history.
CREATE INDEX IF NOT EXISTS agent_queue_deadline ON workflow_agent_jobs(deadline) WHERE state='queued';
CREATE INDEX IF NOT EXISTS agent_started ON workflow_agent_jobs(deadline) WHERE state='started';
DROP INDEX IF EXISTS workflow_agent_pending;

CREATE TRIGGER IF NOT EXISTS cancelled_agent_cleanup
AFTER UPDATE OF status ON node_runs
WHEN NEW.status <> 'running' AND OLD.status='running'
BEGIN
    UPDATE workflow_agent_jobs SET state='settled',brief=''
    WHERE run_id=NEW.run_id AND node_key=NEW.node_key
        AND branch_id=NEW.branch_id AND attempt=NEW.attempt AND state='queued';
END;

UPDATE workflow_agent_jobs AS j SET state='settled',brief=''
WHERE state='queued' AND EXISTS (
    SELECT 1 FROM node_runs n WHERE n.run_id=j.run_id AND n.node_key=j.node_key
    AND n.branch_id=j.branch_id AND n.attempt=j.attempt AND n.status <> 'running'
);
