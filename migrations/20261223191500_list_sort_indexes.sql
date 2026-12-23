-- Covering indexes for the default list sorts. Without them `ORDER BY
-- post_count DESC, id DESC` / `uploaded_at DESC, id DESC` cannot use the
-- single-column indexes to satisfy the full ordering: when many rows share the
-- leading value (e.g. every tag at post_count 0) the planner must sort the
-- whole table before LIMIT. Additive and idempotent, no data changes.

CREATE INDEX IF NOT EXISTS ix_blombooru_tags_post_count_id
    ON blombooru_tags (post_count DESC, id DESC);

CREATE INDEX IF NOT EXISTS ix_blombooru_media_uploaded_at_id
    ON blombooru_media (uploaded_at DESC, id DESC);
