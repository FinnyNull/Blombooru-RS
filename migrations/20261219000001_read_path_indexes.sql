-- Read-path performance indexes. Additive and idempotent: existing Python
-- Blombooru databases may already contain some of these from upstream or
-- earlier tuning; `IF NOT EXISTS` leaves them untouched. No data is changed.

-- Trigram indexes power substring tag/alias search (e.g. `/api/tags/list?q=`);
-- trigram is a trusted extension in PostgreSQL 17 and does not need superuser.
CREATE EXTENSION IF NOT EXISTS pg_trgm;

-- Tag search/detail/autocomplete.
CREATE INDEX IF NOT EXISTS ix_blombooru_tags_lower_name
    ON blombooru_tags (lower(name));
CREATE INDEX IF NOT EXISTS ix_blombooru_tags_name_trgm
    ON blombooru_tags USING gin (name gin_trgm_ops);
-- Prefix fallback for autocomplete when a short query matches too many rows
-- for trigram GIN to be selective.
CREATE INDEX IF NOT EXISTS ix_blombooru_tags_name_pattern
    ON blombooru_tags (name text_pattern_ops);

-- Alias search and reverse lookup (target_tag_id backs `= ANY($1)` and joins).
CREATE INDEX IF NOT EXISTS ix_blombooru_tag_aliases_lower_name
    ON blombooru_tag_aliases (lower(alias_name));
CREATE INDEX IF NOT EXISTS ix_blombooru_tag_aliases_name_trgm
    ON blombooru_tag_aliases USING gin (alias_name gin_trgm_ops);
CREATE INDEX IF NOT EXISTS ix_blombooru_tag_aliases_name_pattern
    ON blombooru_tag_aliases (alias_name text_pattern_ops);
CREATE INDEX IF NOT EXISTS ix_blombooru_tag_aliases_target_tag_id
    ON blombooru_tag_aliases (target_tag_id);

-- The `blombooru_media_tags` primary key starts with media_id; tag filters,
-- co-occurrence/related-tag queries, and post_count maintenance need tag_id.
CREATE INDEX IF NOT EXISTS ix_blombooru_media_tags_tag_media
    ON blombooru_media_tags (tag_id, media_id);

-- Reverse implication lookups used when expanding/updating implied tags.
CREATE INDEX IF NOT EXISTS ix_blombooru_implication_targets_tag_id
    ON blombooru_implication_targets (tag_id);
CREATE INDEX IF NOT EXISTS ix_blombooru_implication_implied_tag_id
    ON blombooru_implication_implied (tag_id);
