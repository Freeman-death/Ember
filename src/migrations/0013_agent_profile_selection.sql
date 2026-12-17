CREATE TABLE IF NOT EXISTS agent_profile_selection (
    singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
    profile_id TEXT REFERENCES agent_profiles(profile_id) ON DELETE SET NULL
);

INSERT INTO agent_profile_selection (singleton, profile_id)
VALUES (1, (SELECT profile_id FROM agent_profiles WHERE profile_id = 'default'))
ON CONFLICT(singleton) DO NOTHING;
