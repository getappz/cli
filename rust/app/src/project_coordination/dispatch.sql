CREATE TABLE project_dispatches (
    project_id TEXT NOT NULL,
    request_key TEXT NOT NULL,
    request_json TEXT NOT NULL,
    intent_json TEXT NOT NULL,
    applied INTEGER NOT NULL DEFAULT 0 CHECK (applied IN (0, 1)),
    PRIMARY KEY (project_id, request_key)
);
PRAGMA user_version = 2;
