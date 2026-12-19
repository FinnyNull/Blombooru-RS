-- Additive guards ported from upstream backend/app/database.py
-- (check_and_migrate_schema). Every statement is idempotent, so older
-- Python databases gain the newer columns/indexes in place.

-- blombooru_media additions
ALTER TABLE blombooru_media ADD COLUMN IF NOT EXISTS parent_id INTEGER REFERENCES blombooru_media(id) ON DELETE SET NULL;
CREATE INDEX IF NOT EXISTS ix_blombooru_media_parent_id ON blombooru_media(parent_id);
ALTER TABLE blombooru_media ADD COLUMN IF NOT EXISTS parent_sort_position INTEGER;
CREATE INDEX IF NOT EXISTS ix_blombooru_media_parent_sort_position ON blombooru_media(parent_sort_position);
ALTER TABLE blombooru_media ADD COLUMN IF NOT EXISTS share_language VARCHAR(10);
ALTER TABLE blombooru_media ADD COLUMN IF NOT EXISTS description TEXT;
ALTER TABLE blombooru_media ADD COLUMN IF NOT EXISTS description_enlarged BOOLEAN NOT NULL DEFAULT FALSE;
ALTER TABLE blombooru_media ADD COLUMN IF NOT EXISTS transcoded_path VARCHAR(500);
ALTER TABLE blombooru_media ADD COLUMN IF NOT EXISTS phash VARCHAR(64);
ALTER TABLE blombooru_media ADD COLUMN IF NOT EXISTS custom_date TIMESTAMPTZ;
UPDATE blombooru_media SET custom_date = COALESCE(uploaded_at, now()) WHERE custom_date IS NULL;
ALTER TABLE blombooru_media ALTER COLUMN custom_date SET NOT NULL;
CREATE INDEX IF NOT EXISTS ix_blombooru_media_custom_date ON blombooru_media(custom_date);
ALTER TABLE blombooru_media ALTER COLUMN file_size TYPE BIGINT;
ALTER TABLE blombooru_media ALTER COLUMN source TYPE TEXT;

-- blombooru_media_tags implication columns
ALTER TABLE blombooru_media_tags ADD COLUMN IF NOT EXISTS implied BOOLEAN NOT NULL DEFAULT FALSE;
ALTER TABLE blombooru_media_tags ADD COLUMN IF NOT EXISTS implied_by JSONB;

-- blombooru_tags.rating (upstream also drops blombooru_tags_ratings after
-- copying; left untouched here so a rollback to Python stays lossless)
ALTER TABLE blombooru_tags ADD COLUMN IF NOT EXISTS rating ratingenum;
CREATE INDEX IF NOT EXISTS ix_blombooru_tags_rating ON blombooru_tags(rating);

-- blombooru_tag_implications.target_tag_patterns
ALTER TABLE blombooru_tag_implications ADD COLUMN IF NOT EXISTS target_tag_patterns JSONB;

-- blombooru_api_keys.permission
ALTER TABLE blombooru_api_keys ADD COLUMN IF NOT EXISTS permission VARCHAR(32) DEFAULT 'admin' NOT NULL;
CREATE INDEX IF NOT EXISTS ix_blombooru_api_keys_permission ON blombooru_api_keys(permission);

-- blombooru_albums cached columns + default sort + manual sort
ALTER TABLE blombooru_albums ADD COLUMN IF NOT EXISTS cached_rating ratingenum DEFAULT 'safe';
CREATE INDEX IF NOT EXISTS ix_blombooru_albums_cached_rating ON blombooru_albums(cached_rating);
ALTER TABLE blombooru_albums ADD COLUMN IF NOT EXISTS cached_media_count INTEGER DEFAULT 0;
CREATE INDEX IF NOT EXISTS ix_blombooru_albums_cached_media_count ON blombooru_albums(cached_media_count);
ALTER TABLE blombooru_albums ADD COLUMN IF NOT EXISTS cached_direct_media_count INTEGER DEFAULT 0;
ALTER TABLE blombooru_albums ADD COLUMN IF NOT EXISTS sort_position INTEGER;
CREATE INDEX IF NOT EXISTS ix_blombooru_albums_sort_position ON blombooru_albums(sort_position);
ALTER TABLE blombooru_albums ADD COLUMN IF NOT EXISTS default_sort VARCHAR(32);
ALTER TABLE blombooru_albums ADD COLUMN IF NOT EXISTS default_order VARCHAR(8);

-- junction sort positions + indexes
ALTER TABLE blombooru_album_media ADD COLUMN IF NOT EXISTS sort_position INTEGER;
CREATE INDEX IF NOT EXISTS ix_blombooru_album_media_sort_position ON blombooru_album_media(sort_position);
CREATE INDEX IF NOT EXISTS ix_blombooru_album_media_media_id ON blombooru_album_media(media_id);
ALTER TABLE blombooru_album_hierarchy ADD COLUMN IF NOT EXISTS sort_position INTEGER;
CREATE INDEX IF NOT EXISTS ix_blombooru_album_hierarchy_sort_position ON blombooru_album_hierarchy(sort_position);
CREATE INDEX IF NOT EXISTS ix_blombooru_album_hierarchy_child_album_id ON blombooru_album_hierarchy(child_album_id);
