CREATE TABLE IF NOT EXISTS workflow_defs (
    def_id TEXT NOT NULL PRIMARY KEY,
    name TEXT NOT NULL,
    description TEXT NOT NULL DEFAULT '',
    created_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS workflow_def_versions (
    def_id TEXT NOT NULL REFERENCES workflow_defs(def_id),
    version INTEGER NOT NULL,
    status TEXT NOT NULL CHECK (status IN ('draft', 'published', 'archived')),
    input_schema_json TEXT,
    settings_json TEXT NOT NULL DEFAULT '{}',
    created_at INTEGER NOT NULL,
    published_at INTEGER,
    checksum TEXT,
    PRIMARY KEY (def_id, version)
);
CREATE INDEX IF NOT EXISTS idx_workflow_def_versions_status
    ON workflow_def_versions(def_id, status, version);

CREATE TABLE IF NOT EXISTS workflow_nodes (
    def_id TEXT NOT NULL,
    version INTEGER NOT NULL,
    node_key TEXT NOT NULL,
    kind TEXT NOT NULL,
    label TEXT NOT NULL DEFAULT '',
    config_json TEXT NOT NULL DEFAULT '{}',
    break_before INTEGER NOT NULL DEFAULT 0 CHECK (break_before IN (0, 1)),
    pos_x REAL,
    pos_y REAL,
    PRIMARY KEY (def_id, version, node_key),
    FOREIGN KEY (def_id, version) REFERENCES workflow_def_versions(def_id, version)
);

CREATE TABLE IF NOT EXISTS workflow_edges (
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
CREATE INDEX IF NOT EXISTS idx_workflow_edges_from
    ON workflow_edges(def_id, version, from_node, from_port);
CREATE INDEX IF NOT EXISTS idx_workflow_edges_to
    ON workflow_edges(def_id, version, to_node);
