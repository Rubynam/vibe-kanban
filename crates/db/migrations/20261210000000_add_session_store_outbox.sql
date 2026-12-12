-- Outbox of changes to send to session-store (spec 02, story 8a).
--
-- Triggers write a row for every change that session-store must hear about,
-- in the same transaction as the change. A row only names what changed: the
-- events are built from the current state when the row is sent. Nothing is
-- written unless `session_store_state.enabled` is '1', which the local server
-- sets at startup when session-store is configured.

-- Key/value: `enabled`, `stream_epoch`, `backfilled_instance`.
CREATE TABLE session_store_state (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
);

CREATE TABLE session_store_outbox (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    -- No foreign key: a row outlives the deleted session it reports.
    session_id  BLOB NOT NULL,
    -- `full` is queued by the sender itself: send the whole session again.
    kind        TEXT NOT NULL
                   CHECK (kind IN ('session', 'turn', 'status', 'deleted', 'full')),
    turn_id     BLOB,
    -- The target status of a `status` row.
    status      TEXT
                   CHECK (status IS NULL
                          OR status IN ('todo', 'pending', 'running', 'idle', 'failed', 'done')),
    -- For `full`: send it as a backfill (after an eviction).
    backfill    INTEGER NOT NULL DEFAULT 0,
    at          TEXT NOT NULL DEFAULT (datetime('now', 'subsec')),
    -- Sends answered `507 storage_full`.
    attempts    INTEGER NOT NULL DEFAULT 0,
    -- Set when the row is dead-lettered; it is then never sent.
    dead_at     TEXT,
    error_code  TEXT
);

CREATE INDEX idx_session_store_outbox_pending
    ON session_store_outbox (session_id, id) WHERE dead_at IS NULL;

-- What session-store was last told about a session.
CREATE TABLE session_store_session (
    session_id  BLOB PRIMARY KEY,
    last_status TEXT,
    seq         INTEGER NOT NULL DEFAULT 0
);

-- Created → `todo`. The session itself is sent first.
CREATE TRIGGER session_store_session_inserted
AFTER INSERT ON sessions
FOR EACH ROW
WHEN EXISTS (SELECT 1 FROM session_store_state WHERE key = 'enabled' AND value = '1')
BEGIN
    INSERT INTO session_store_outbox (session_id, kind) VALUES (NEW.id, 'session');
    INSERT INTO session_store_outbox (session_id, kind, status) VALUES (NEW.id, 'status', 'todo');
END;

CREATE TRIGGER session_store_session_updated
AFTER UPDATE OF name, executor ON sessions
FOR EACH ROW
WHEN EXISTS (SELECT 1 FROM session_store_state WHERE key = 'enabled' AND value = '1')
    AND (OLD.name IS NOT NEW.name OR OLD.executor IS NOT NEW.executor)
BEGIN
    INSERT INTO session_store_outbox (session_id, kind) VALUES (NEW.id, 'session');
END;

-- Also fires for the cascade from a deleted workspace.
CREATE TRIGGER session_store_session_deleted
AFTER DELETE ON sessions
FOR EACH ROW
WHEN EXISTS (SELECT 1 FROM session_store_state WHERE key = 'enabled' AND value = '1')
BEGIN
    INSERT INTO session_store_outbox (session_id, kind) VALUES (OLD.id, 'deleted');
END;

-- Coding-agent process inserted → `pending`, then `running`. Not in an
-- archived workspace: the store keeps `done` there.
CREATE TRIGGER session_store_process_inserted
AFTER INSERT ON execution_processes
FOR EACH ROW
WHEN EXISTS (SELECT 1 FROM session_store_state WHERE key = 'enabled' AND value = '1')
    AND NEW.run_reason = 'codingagent'
    AND NEW.dropped = 0
    AND NOT EXISTS (SELECT 1 FROM sessions s JOIN workspaces w ON w.id = s.workspace_id
                    WHERE s.id = NEW.session_id AND w.archived = 1)
BEGIN
    INSERT INTO session_store_outbox (session_id, kind, status)
        VALUES (NEW.session_id, 'status', 'pending');
    INSERT INTO session_store_outbox (session_id, kind, status)
        VALUES (NEW.session_id, 'status', 'running');
END;

-- Completed → `idle`; failed or killed → `failed`.
CREATE TRIGGER session_store_process_finished
AFTER UPDATE OF status ON execution_processes
FOR EACH ROW
WHEN EXISTS (SELECT 1 FROM session_store_state WHERE key = 'enabled' AND value = '1')
    AND NEW.run_reason = 'codingagent'
    AND NEW.dropped = 0
    AND OLD.status IS NOT NEW.status
    AND NEW.status IN ('completed', 'failed', 'killed')
    AND NOT EXISTS (SELECT 1 FROM sessions s JOIN workspaces w ON w.id = s.workspace_id
                    WHERE s.id = NEW.session_id AND w.archived = 1)
BEGIN
    INSERT INTO session_store_outbox (session_id, kind, status)
        VALUES (NEW.session_id, 'status',
                CASE NEW.status WHEN 'completed' THEN 'idle' ELSE 'failed' END);
END;

CREATE TRIGGER session_store_turn_inserted
AFTER INSERT ON coding_agent_turns
FOR EACH ROW
WHEN EXISTS (SELECT 1 FROM session_store_state WHERE key = 'enabled' AND value = '1')
BEGIN
    INSERT INTO session_store_outbox (session_id, kind, turn_id)
        SELECT ep.session_id, 'turn', NEW.id
        FROM execution_processes ep
        WHERE ep.id = NEW.execution_process_id
          AND ep.run_reason = 'codingagent'
          AND ep.dropped = 0;
END;

CREATE TRIGGER session_store_turn_updated
AFTER UPDATE OF prompt, summary ON coding_agent_turns
FOR EACH ROW
WHEN EXISTS (SELECT 1 FROM session_store_state WHERE key = 'enabled' AND value = '1')
    AND (OLD.prompt IS NOT NEW.prompt OR OLD.summary IS NOT NEW.summary)
BEGIN
    INSERT INTO session_store_outbox (session_id, kind, turn_id)
        SELECT ep.session_id, 'turn', NEW.id
        FROM execution_processes ep
        WHERE ep.id = NEW.execution_process_id
          AND ep.run_reason = 'codingagent'
          AND ep.dropped = 0;
END;

-- Workspace archived → `done` for each of its sessions.
CREATE TRIGGER session_store_workspace_archived
AFTER UPDATE OF archived ON workspaces
FOR EACH ROW
WHEN EXISTS (SELECT 1 FROM session_store_state WHERE key = 'enabled' AND value = '1')
    AND OLD.archived = 0
    AND NEW.archived = 1
BEGIN
    INSERT INTO session_store_outbox (session_id, kind, status)
        SELECT s.id, 'status', 'done' FROM sessions s WHERE s.workspace_id = NEW.id;
END;

-- Coding-agent process dropped (reset or retry): the latest status may now
-- come from an earlier process, so send the whole session again.
CREATE TRIGGER session_store_process_dropped
AFTER UPDATE OF dropped ON execution_processes
FOR EACH ROW
WHEN EXISTS (SELECT 1 FROM session_store_state WHERE key = 'enabled' AND value = '1')
    AND NEW.run_reason = 'codingagent'
    AND OLD.dropped = 0
    AND NEW.dropped = 1
BEGIN
    INSERT INTO session_store_outbox (session_id, kind) VALUES (NEW.session_id, 'full');
END;

-- Workspace unarchived: `done` no longer holds, send each session again.
CREATE TRIGGER session_store_workspace_unarchived
AFTER UPDATE OF archived ON workspaces
FOR EACH ROW
WHEN EXISTS (SELECT 1 FROM session_store_state WHERE key = 'enabled' AND value = '1')
    AND OLD.archived = 1
    AND NEW.archived = 0
BEGIN
    INSERT INTO session_store_outbox (session_id, kind)
        SELECT s.id, 'full' FROM sessions s WHERE s.workspace_id = NEW.id;
END;
