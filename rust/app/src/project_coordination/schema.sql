CREATE TABLE project_coordination (
    project_id TEXT PRIMARY KEY,
    state_json TEXT NOT NULL CHECK (json_valid(state_json))
);
PRAGMA user_version = 1;
