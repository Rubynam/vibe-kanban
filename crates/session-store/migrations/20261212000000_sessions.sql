-- Sessions and the keywords derived from them (spec 05). Conversation text is
-- in chunk.text only. Every key of org data starts with org_id.

-- One row. A new database is a new store: its id tells local servers to send
-- everything again.
CREATE TABLE store_meta (
    only_row           boolean PRIMARY KEY DEFAULT true CHECK (only_row),
    instance_id        uuid    NOT NULL DEFAULT gen_random_uuid(),
    -- What every chunk_keyword row was made with. 0 until the first startup.
    normalizer_version integer NOT NULL DEFAULT 0
);
INSERT INTO store_meta DEFAULT VALUES;

-- Each batch locks the row of its org, so batches of one org do not overlap.
CREATE TABLE org_revision (
    org_id   uuid   PRIMARY KEY,
    revision bigint NOT NULL
);

CREATE TABLE project (
    org_id     uuid        NOT NULL,
    id         uuid        NOT NULL,
    -- The local server's id. Null only for the org's `unassigned` project.
    local_id   uuid,
    name       text        NOT NULL,
    updated_at timestamptz NOT NULL,
    PRIMARY KEY (org_id, id),
    UNIQUE NULLS NOT DISTINCT (org_id, local_id)
);

CREATE TABLE session (
    org_id          uuid        NOT NULL,
    id              uuid        NOT NULL,
    project_id      uuid        NOT NULL,
    name            text,
    status          text        NOT NULL,
    status_since    timestamptz NOT NULL,
    executor        text        NOT NULL,
    active_subagent text,
    -- The last status event applied; both null until the first.
    stream_epoch    uuid,
    stream_seq      bigint,
    created_at      timestamptz NOT NULL,
    updated_at      timestamptz NOT NULL,
    PRIMARY KEY (org_id, id),
    FOREIGN KEY (org_id, project_id) REFERENCES project (org_id, id) ON DELETE CASCADE
);
CREATE INDEX session_by_project ON session (org_id, project_id);
CREATE INDEX session_by_status_since ON session (org_id, status_since DESC, id);

CREATE TABLE state_transition (
    org_id     uuid        NOT NULL,
    -- The order applied. `at` is the sender's clock and may go back.
    id         bigserial   NOT NULL,
    session_id uuid        NOT NULL,
    "from"     text,
    "to"       text        NOT NULL,
    at         timestamptz NOT NULL,
    kind       text        NOT NULL,
    PRIMARY KEY (org_id, session_id, id),
    FOREIGN KEY (org_id, session_id) REFERENCES session (org_id, id) ON DELETE CASCADE
);

CREATE TABLE turn (
    org_id       uuid        NOT NULL,
    id           uuid        NOT NULL,
    session_id   uuid        NOT NULL,
    content_hash text        NOT NULL,
    -- Bytes of the joined chunks that are the prompt. Null without one.
    prompt_len   integer,
    created_at   timestamptz NOT NULL,
    updated_at   timestamptz NOT NULL,
    PRIMARY KEY (org_id, id) INCLUDE (session_id),
    FOREIGN KEY (org_id, session_id) REFERENCES session (org_id, id) ON DELETE CASCADE
);
CREATE INDEX turn_by_session ON turn (org_id, session_id);

CREATE TABLE chunk (
    org_id  uuid    NOT NULL,
    id      uuid    NOT NULL,
    turn_id uuid    NOT NULL,
    part    integer NOT NULL,
    text    text    NOT NULL,
    -- The included columns spare searches the pages that hold the text.
    PRIMARY KEY (org_id, id) INCLUDE (turn_id, part),
    UNIQUE (org_id, turn_id, part),
    FOREIGN KEY (org_id, turn_id) REFERENCES turn (org_id, id) ON DELETE CASCADE
);

CREATE TABLE chunk_keyword (
    org_id             uuid    NOT NULL,
    chunk_id           uuid    NOT NULL,
    -- A hash of `key`, which can be longer than an index entry may be.
    key_id             uuid    NOT NULL,
    -- Of the chunk's session, and changed with it. A search in a few projects
    -- would otherwise read every mention of a common word in the org.
    project_id         uuid    NOT NULL,
    key                text    NOT NULL,
    aliases            text[]  NOT NULL,
    count              integer NOT NULL,
    normalizer_version integer NOT NULL,
    PRIMARY KEY (org_id, key_id, project_id, chunk_id) INCLUDE (count),
    FOREIGN KEY (org_id, chunk_id) REFERENCES chunk (org_id, id) ON DELETE CASCADE
);
CREATE INDEX chunk_keyword_by_chunk ON chunk_keyword (org_id, chunk_id);
