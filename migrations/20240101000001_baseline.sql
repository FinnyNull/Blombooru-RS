-- Baseline schema identical to upstream Python (SCHEMA_VERSION 19,
-- backend/app/models.py). Idempotent: safe on a database the Python app
-- already created, and on a fresh database.
DO $$ BEGIN CREATE TYPE ratingenum AS ENUM ('safe', 'questionable', 'explicit'); EXCEPTION WHEN duplicate_object THEN NULL; END $$;
DO $$ BEGIN CREATE TYPE tagcategoryenum AS ENUM ('general', 'artist', 'character', 'copyright', 'meta'); EXCEPTION WHEN duplicate_object THEN NULL; END $$;
DO $$ BEGIN CREATE TYPE filetypeenum AS ENUM ('image', 'video', 'gif'); EXCEPTION WHEN duplicate_object THEN NULL; END $$;

CREATE TABLE IF NOT EXISTS blombooru_users (
    id SERIAL PRIMARY KEY,
    username VARCHAR(50) NOT NULL,
    password_hash VARCHAR(255) NOT NULL,
    created_at TIMESTAMPTZ DEFAULT now()
);
CREATE UNIQUE INDEX IF NOT EXISTS ix_blombooru_users_username ON blombooru_users(username);
CREATE INDEX IF NOT EXISTS ix_blombooru_users_id ON blombooru_users(id);

CREATE TABLE IF NOT EXISTS blombooru_tags (
    id SERIAL PRIMARY KEY,
    name VARCHAR(255) NOT NULL,
    category tagcategoryenum DEFAULT 'general',
    rating ratingenum,
    post_count INTEGER DEFAULT 0,
    created_at TIMESTAMPTZ DEFAULT now()
);
CREATE UNIQUE INDEX IF NOT EXISTS ix_blombooru_tags_name ON blombooru_tags(name);
CREATE INDEX IF NOT EXISTS ix_blombooru_tags_category ON blombooru_tags(category);
CREATE INDEX IF NOT EXISTS ix_blombooru_tags_rating ON blombooru_tags(rating);
CREATE INDEX IF NOT EXISTS ix_blombooru_tags_post_count ON blombooru_tags(post_count);
CREATE INDEX IF NOT EXISTS ix_blombooru_tags_id ON blombooru_tags(id);

CREATE TABLE IF NOT EXISTS blombooru_media (
    id SERIAL PRIMARY KEY,
    filename VARCHAR(255) NOT NULL,
    path VARCHAR(500) NOT NULL,
    transcoded_path VARCHAR(500),
    thumbnail_path VARCHAR(500),
    hash VARCHAR(64),
    phash VARCHAR(64),
    file_type filetypeenum NOT NULL,
    mime_type VARCHAR(100),
    file_size BIGINT,
    width INTEGER,
    height INTEGER,
    duration DOUBLE PRECISION,
    rating ratingenum DEFAULT 'safe',
    uploaded_at TIMESTAMPTZ DEFAULT now(),
    custom_date TIMESTAMPTZ NOT NULL DEFAULT now(),
    is_shared BOOLEAN DEFAULT FALSE,
    share_uuid VARCHAR(36),
    share_ai_metadata BOOLEAN DEFAULT FALSE,
    share_language VARCHAR(10),
    source TEXT,
    description TEXT,
    description_enlarged BOOLEAN NOT NULL DEFAULT FALSE,
    parent_id INTEGER REFERENCES blombooru_media(id) ON DELETE SET NULL,
    parent_sort_position INTEGER
);
CREATE UNIQUE INDEX IF NOT EXISTS ix_blombooru_media_path ON blombooru_media(path);
CREATE UNIQUE INDEX IF NOT EXISTS ix_blombooru_media_hash ON blombooru_media(hash);
CREATE UNIQUE INDEX IF NOT EXISTS ix_blombooru_media_share_uuid ON blombooru_media(share_uuid);
CREATE INDEX IF NOT EXISTS ix_blombooru_media_rating ON blombooru_media(rating);
CREATE INDEX IF NOT EXISTS ix_blombooru_media_uploaded_at ON blombooru_media(uploaded_at);
CREATE INDEX IF NOT EXISTS ix_blombooru_media_custom_date ON blombooru_media(custom_date);
CREATE INDEX IF NOT EXISTS ix_blombooru_media_is_shared ON blombooru_media(is_shared);
CREATE INDEX IF NOT EXISTS ix_blombooru_media_parent_id ON blombooru_media(parent_id);
CREATE INDEX IF NOT EXISTS ix_blombooru_media_parent_sort_position ON blombooru_media(parent_sort_position);
CREATE INDEX IF NOT EXISTS ix_blombooru_media_id ON blombooru_media(id);

CREATE TABLE IF NOT EXISTS blombooru_media_tags (
    media_id INTEGER NOT NULL REFERENCES blombooru_media(id) ON DELETE CASCADE,
    tag_id INTEGER NOT NULL REFERENCES blombooru_tags(id) ON DELETE CASCADE,
    implied BOOLEAN NOT NULL DEFAULT FALSE,
    implied_by JSONB,
    PRIMARY KEY (media_id, tag_id)
);

CREATE TABLE IF NOT EXISTS blombooru_tag_aliases (
    id SERIAL PRIMARY KEY,
    alias_name VARCHAR(255) NOT NULL,
    target_tag_id INTEGER NOT NULL REFERENCES blombooru_tags(id) ON DELETE CASCADE
);
CREATE UNIQUE INDEX IF NOT EXISTS ix_blombooru_tag_aliases_alias_name ON blombooru_tag_aliases(alias_name);
CREATE INDEX IF NOT EXISTS ix_blombooru_tag_aliases_id ON blombooru_tag_aliases(id);

CREATE TABLE IF NOT EXISTS blombooru_tag_implications (
    id SERIAL PRIMARY KEY,
    created_at TIMESTAMPTZ DEFAULT now(),
    target_tag_patterns JSONB
);
CREATE INDEX IF NOT EXISTS ix_blombooru_tag_implications_id ON blombooru_tag_implications(id);

CREATE TABLE IF NOT EXISTS blombooru_implication_targets (
    implication_id INTEGER NOT NULL REFERENCES blombooru_tag_implications(id) ON DELETE CASCADE,
    tag_id INTEGER NOT NULL REFERENCES blombooru_tags(id) ON DELETE CASCADE,
    PRIMARY KEY (implication_id, tag_id)
);

CREATE TABLE IF NOT EXISTS blombooru_implication_implied (
    implication_id INTEGER NOT NULL REFERENCES blombooru_tag_implications(id) ON DELETE CASCADE,
    tag_id INTEGER NOT NULL REFERENCES blombooru_tags(id) ON DELETE CASCADE,
    PRIMARY KEY (implication_id, tag_id)
);

CREATE TABLE IF NOT EXISTS blombooru_albums (
    id SERIAL PRIMARY KEY,
    name VARCHAR(255) NOT NULL,
    created_at TIMESTAMPTZ DEFAULT now(),
    updated_at TIMESTAMPTZ DEFAULT now(),
    last_modified TIMESTAMPTZ DEFAULT now(),
    cached_rating ratingenum DEFAULT 'safe',
    cached_media_count INTEGER DEFAULT 0,
    cached_direct_media_count INTEGER DEFAULT 0,
    sort_position INTEGER,
    default_sort VARCHAR(32),
    default_order VARCHAR(8)
);
CREATE INDEX IF NOT EXISTS ix_blombooru_albums_name ON blombooru_albums(name);
CREATE INDEX IF NOT EXISTS ix_blombooru_albums_created_at ON blombooru_albums(created_at);
CREATE INDEX IF NOT EXISTS ix_blombooru_albums_last_modified ON blombooru_albums(last_modified);
CREATE INDEX IF NOT EXISTS ix_blombooru_albums_cached_rating ON blombooru_albums(cached_rating);
CREATE INDEX IF NOT EXISTS ix_blombooru_albums_cached_media_count ON blombooru_albums(cached_media_count);
CREATE INDEX IF NOT EXISTS ix_blombooru_albums_sort_position ON blombooru_albums(sort_position);
CREATE INDEX IF NOT EXISTS ix_blombooru_albums_id ON blombooru_albums(id);

CREATE TABLE IF NOT EXISTS blombooru_album_media (
    album_id INTEGER NOT NULL REFERENCES blombooru_albums(id) ON DELETE CASCADE,
    media_id INTEGER NOT NULL REFERENCES blombooru_media(id) ON DELETE CASCADE,
    added_at TIMESTAMPTZ DEFAULT now(),
    sort_position INTEGER,
    PRIMARY KEY (album_id, media_id)
);
CREATE INDEX IF NOT EXISTS ix_blombooru_album_media_media_id ON blombooru_album_media(media_id);
CREATE INDEX IF NOT EXISTS ix_blombooru_album_media_added_at ON blombooru_album_media(added_at);
CREATE INDEX IF NOT EXISTS ix_blombooru_album_media_sort_position ON blombooru_album_media(sort_position);

CREATE TABLE IF NOT EXISTS blombooru_album_hierarchy (
    parent_album_id INTEGER NOT NULL REFERENCES blombooru_albums(id) ON DELETE CASCADE,
    child_album_id INTEGER NOT NULL REFERENCES blombooru_albums(id) ON DELETE CASCADE,
    sort_position INTEGER,
    PRIMARY KEY (parent_album_id, child_album_id)
);
CREATE INDEX IF NOT EXISTS ix_blombooru_album_hierarchy_child_album_id ON blombooru_album_hierarchy(child_album_id);
CREATE INDEX IF NOT EXISTS ix_blombooru_album_hierarchy_sort_position ON blombooru_album_hierarchy(sort_position);

CREATE TABLE IF NOT EXISTS blombooru_api_keys (
    id SERIAL PRIMARY KEY,
    key_hash VARCHAR(64) NOT NULL,
    key_prefix VARCHAR(12) NOT NULL,
    name VARCHAR(64),
    user_id INTEGER NOT NULL REFERENCES blombooru_users(id) ON DELETE CASCADE,
    created_at TIMESTAMPTZ DEFAULT now(),
    last_used_at TIMESTAMPTZ,
    is_active BOOLEAN DEFAULT TRUE,
    permission VARCHAR(32) NOT NULL DEFAULT 'read'
);
CREATE UNIQUE INDEX IF NOT EXISTS ix_blombooru_api_keys_key_hash ON blombooru_api_keys(key_hash);
CREATE INDEX IF NOT EXISTS ix_blombooru_api_keys_permission ON blombooru_api_keys(permission);
CREATE INDEX IF NOT EXISTS ix_blombooru_api_keys_is_active ON blombooru_api_keys(is_active);
CREATE INDEX IF NOT EXISTS ix_blombooru_api_keys_id ON blombooru_api_keys(id);

CREATE TABLE IF NOT EXISTS blombooru_booru_config (
    domain VARCHAR PRIMARY KEY,
    username VARCHAR,
    api_key VARCHAR,
    created_at TIMESTAMPTZ DEFAULT now(),
    updated_at TIMESTAMPTZ DEFAULT now()
);
