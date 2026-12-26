CREATE INDEX IF NOT EXISTS runs_session ON runs(json_extract(request_json,'$.external_session_id'),json_extract(request_json,'$.external_turn_id'),created_at,id);
CREATE INDEX IF NOT EXISTS active_sessions ON runs(json_extract(request_json,'$.external_session_id'),status)
    WHERE result_json IS NULL;
CREATE INDEX IF NOT EXISTS first_events ON event_journal(session_id,id,run_id) WHERE run_seq=1;
CREATE INDEX IF NOT EXISTS runs_scheduler ON runs(status,lease_until) WHERE result_json IS NULL;
CREATE TABLE IF NOT EXISTS execution (
    run_id TEXT PRIMARY KEY REFERENCES runs(id) ON DELETE CASCADE,
    phase TEXT NOT NULL, revision INTEGER NOT NULL, step INTEGER NOT NULL DEFAULT 0,
    generation INTEGER NOT NULL DEFAULT 0, checkpoint TEXT NOT NULL DEFAULT '{}'
);
CREATE TABLE IF NOT EXISTS tool_operations (
    run_id TEXT NOT NULL REFERENCES runs(id) ON DELETE CASCADE,
    generation INTEGER NOT NULL, slot INTEGER NOT NULL, call_id TEXT NOT NULL,
    name TEXT NOT NULL, arguments TEXT NOT NULL, state TEXT NOT NULL,
    receipt TEXT, PRIMARY KEY(run_id,generation,slot)
);
CREATE TABLE IF NOT EXISTS objects (
    digest TEXT PRIMARY KEY, bytes INTEGER NOT NULL, inline_data BLOB
);
CREATE TABLE IF NOT EXISTS object_refs (
    run_id TEXT NOT NULL REFERENCES runs(id) ON DELETE CASCADE,
    digest TEXT NOT NULL REFERENCES objects(digest), PRIMARY KEY(run_id,digest)
);
CREATE INDEX IF NOT EXISTS object_owners ON object_refs(digest);
CREATE TABLE IF NOT EXISTS waits (
    id TEXT PRIMARY KEY, run_id TEXT NOT NULL REFERENCES runs(id) ON DELETE CASCADE,
    generation INTEGER NOT NULL, slot INTEGER NOT NULL, kind TEXT NOT NULL,
    binding TEXT NOT NULL, payload TEXT NOT NULL, created_at INTEGER NOT NULL,
    deadline INTEGER, decision TEXT, decided_at INTEGER,
    UNIQUE(run_id,generation,slot,kind)
);
CREATE INDEX IF NOT EXISTS waits_due ON waits(deadline) WHERE decision IS NULL;
CREATE INDEX IF NOT EXISTS waits_pending ON waits(kind,created_at) WHERE decision IS NULL;
CREATE TABLE IF NOT EXISTS inbox (
    id TEXT PRIMARY KEY,
    session_id TEXT NOT NULL,
    content TEXT NOT NULL,
    attachments_json TEXT NOT NULL,
    position INTEGER NOT NULL,
    status TEXT NOT NULL,
    agent_id TEXT NOT NULL,
    model_id TEXT NOT NULL,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS inbox_order ON inbox(session_id, status, position, created_at);
CREATE TABLE IF NOT EXISTS projection_queue(
    run_id TEXT PRIMARY KEY REFERENCES runs(id) ON DELETE CASCADE
);
CREATE TABLE IF NOT EXISTS projected_runs (
    run_id TEXT PRIMARY KEY REFERENCES runs(id) ON DELETE CASCADE
);

-- A newer terminal turn supersedes an older summary request.
CREATE TABLE IF NOT EXISTS compaction_jobs (
    session_id TEXT PRIMARY KEY,
    run_id TEXT NOT NULL REFERENCES runs(id) ON DELETE CASCADE,
    token TEXT, available_at INTEGER NOT NULL DEFAULT 0,
    failures INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS compaction_due ON compaction_jobs(available_at);
CREATE TABLE IF NOT EXISTS delegations (
    parent_id TEXT NOT NULL, generation INTEGER NOT NULL, slot INTEGER NOT NULL,
    child_id TEXT PRIMARY KEY REFERENCES runs(id) ON DELETE CASCADE,
    worker_name TEXT NOT NULL,
    UNIQUE(parent_id,generation,slot),
    FOREIGN KEY(parent_id,generation,slot) REFERENCES tool_operations(run_id,generation,slot) ON DELETE CASCADE
);

CREATE TABLE IF NOT EXISTS session_forks (
    command_id TEXT PRIMARY KEY,
    source_session TEXT NOT NULL, source_run TEXT NOT NULL,
    target_session TEXT NOT NULL UNIQUE
);
CREATE TABLE IF NOT EXISTS fork_points (
    command_id TEXT PRIMARY KEY REFERENCES session_forks(command_id) ON DELETE CASCADE,
    cursor INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS session_lifecycle (
    session_id TEXT PRIMARY KEY,
    archived_at TEXT,
    deleting INTEGER NOT NULL DEFAULT 0,
    deleted INTEGER NOT NULL DEFAULT 0
);
