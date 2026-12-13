-- Every id the store makes is a UUIDv7. Postgres 16 has no function for that:
-- this one puts the milliseconds since 1970 in the first 48 bits of a UUIDv4
-- and changes the version.
CREATE FUNCTION new_uuid_v7() RETURNS uuid LANGUAGE sql VOLATILE AS $$
    SELECT encode(
        set_bit(set_bit(
            overlay(
                uuid_send(gen_random_uuid())
                PLACING substring(int8send((extract(epoch FROM clock_timestamp()) * 1000)::bigint) FROM 3)
                FROM 1 FOR 6
            ), 52, 1), 53, 1),
        'hex')::uuid
$$;

-- An existing store gets a new id too, so local servers send everything once
-- more. Nothing that is already here changes.
ALTER TABLE store_meta ALTER COLUMN instance_id SET DEFAULT new_uuid_v7();
UPDATE store_meta SET instance_id = new_uuid_v7();

-- Chunk ids were UUIDv5 of the turn and part, so two orgs could have the same.
-- The keywords point to the chunks. Version 0 makes the server derive them
-- again at startup, which is cheaper than to change every row.
TRUNCATE chunk_keyword;
UPDATE store_meta SET normalizer_version = 0;
UPDATE chunk SET id = new_uuid_v7();
