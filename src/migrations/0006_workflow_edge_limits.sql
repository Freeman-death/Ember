-- Both PR #39 schemas converge here. Copy without casts or conflict
-- handling so a bad limit or missing endpoint aborts the transaction.
CREATE TABLE workflow_edges_rebuilt (
    def_id TEXT NOT NULL,
    version INTEGER NOT NULL,
    edge_id TEXT NOT NULL,
    from_node TEXT NOT NULL,
    from_port TEXT NOT NULL DEFAULT 'ok',
    to_node TEXT NOT NULL,
    max_traversals INTEGER CHECK (max_traversals IS NULL OR
        (typeof(max_traversals) = 'integer' AND max_traversals > 0)),
    on_exhausted TEXT,
    PRIMARY KEY (def_id, version, edge_id),
    FOREIGN KEY (def_id, version, from_node) REFERENCES workflow_nodes(def_id, version, node_key),
    FOREIGN KEY (def_id, version, to_node) REFERENCES workflow_nodes(def_id, version, node_key),
    FOREIGN KEY (def_id, version, on_exhausted) REFERENCES workflow_nodes(def_id, version, node_key)
);
INSERT INTO workflow_edges_rebuilt
    (def_id, version, edge_id, from_node, from_port, to_node, max_traversals, on_exhausted)
    SELECT def_id, version, edge_id, from_node, from_port, to_node, max_traversals, on_exhausted
    FROM workflow_edges;
DROP TABLE workflow_edges;
ALTER TABLE workflow_edges_rebuilt RENAME TO workflow_edges;
CREATE INDEX idx_workflow_edges_from
    ON workflow_edges(def_id, version, from_node, from_port);
CREATE INDEX idx_workflow_edges_to
    ON workflow_edges(def_id, version, to_node);
