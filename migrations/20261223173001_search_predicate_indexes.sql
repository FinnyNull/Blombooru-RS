-- Search predicate indexes. Additive and idempotent: existing databases keep
-- their data and any equivalent indexes already created by upstream or
-- earlier tuning (`IF NOT EXISTS`). No data is changed.

-- pg_trgm backs leading-wildcard ILIKE (filename:/name: and source: search).
-- Already a trusted extension on PostgreSQL 17 (also created by
-- 20261219000001_read_path_indexes.sql).
CREATE EXTENSION IF NOT EXISTS pg_trgm;

-- `filename:` / `name:` filters use `filename ILIKE '%…%'`.
CREATE INDEX IF NOT EXISTS ix_blombooru_media_filename_trgm
    ON blombooru_media USING gin (filename gin_trgm_ops);
-- `source:` filters use `source ILIKE '%…%'`.
CREATE INDEX IF NOT EXISTS ix_blombooru_media_source_trgm
    ON blombooru_media USING gin (source gin_trgm_ops);

-- Album name resolution (`lower(name) = lower($1)`) and album list search
-- (`lower(name) ILIKE '%q%'`).
CREATE INDEX IF NOT EXISTS ix_blombooru_albums_lower_name
    ON blombooru_albums (lower(name));
CREATE INDEX IF NOT EXISTS ix_blombooru_albums_lower_name_trgm
    ON blombooru_albums USING gin (lower(name) gin_trgm_ops);
