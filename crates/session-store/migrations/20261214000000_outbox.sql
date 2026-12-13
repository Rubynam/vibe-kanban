-- What the vector index does not have yet (spec 05). Each batch adds its rows
-- in its own transaction, and the indexer removes them. Ids only, never text.
CREATE TABLE outbox (
    org_id          uuid        NOT NULL,
    -- session_state, chunk_upsert, chunk_delete or session_purge
    kind            text        NOT NULL,
    -- The chunk or session. Not a foreign key: it may be gone.
    entity_id       uuid        NOT NULL,
    -- Grows with each change, so the indexer notices one it has not seen.
    seq             bigserial   NOT NULL,
    -- Of the first change that waits.
    created_at      timestamptz NOT NULL DEFAULT now(),
    attempts        integer     NOT NULL DEFAULT 0,
    next_attempt_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (org_id, kind, entity_id)
);
CREATE INDEX outbox_by_seq ON outbox (seq);

-- The collection made from this database, and the store instance it was made
-- for. Any other collection is built again.
ALTER TABLE store_meta
    ADD COLUMN index_collection  text,
    ADD COLUMN index_instance_id uuid;
