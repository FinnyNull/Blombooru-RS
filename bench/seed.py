#!/usr/bin/env python3
"""Generate deterministic seed SQL for a Blombooru database.

Usage:
    python3 seed.py --style rs | psql -d bench_rs
    python3 seed.py --style py | psql -d bench_py

The logical dataset is identical for both: 300 media rows, 1200 tags and 8
tags per media plus a popular tag, so listing/search endpoints return
comparable work.

Blombooru-RS (storage-port) is a storage drop-in replacement for the Python
application and uses the same schema (blombooru_* tables and upstream enum
types). Both styles therefore generate the same SQL shape; --style is kept so
existing benchmark commands keep working.
"""

import argparse
import sys

MEDIA_COUNT = 300
TAG_COUNT = 1200
TAGS_PER_MEDIA = 8

# Both applications share the upstream Python schema.
ENUM_TYPES = ("filetypeenum", "ratingenum", "tagcategoryenum")


def build(prefix, types, media_count=MEDIA_COUNT, tag_count=TAG_COUNT):
    p = f"{prefix}_" if prefix else ""
    file_t, rating_t, category_t = types
    return f"""
BEGIN;
TRUNCATE {p}media_tags, {p}tags, {p}media RESTART IDENTITY CASCADE;

INSERT INTO {p}media
    (filename, path, hash, file_type, mime_type, file_size, width, height,
     rating, uploaded_at, custom_date, is_shared, share_ai_metadata)
SELECT
    'img_' || lpad(i::text, 4, '0') || '.jpg',
    'original/img_' || lpad(i::text, 4, '0') || '.jpg',
    md5('media-' || i) || md5('salt-' || i),
    'image'::{file_t},
    'image/jpeg',
    100000 + i,
    1920,
    1080,
    (CASE i % 3 WHEN 0 THEN 'safe' WHEN 1 THEN 'questionable' ELSE 'explicit' END)::{rating_t},
    now() - (i || ' minutes')::interval,
    now() - (i || ' minutes')::interval,
    false,
    false
FROM generate_series(1, {media_count}) AS g(i);

INSERT INTO {p}tags (name, category, post_count)
SELECT
    'tag_' || lpad(i::text, 4, '0'),
    (CASE i % 5 WHEN 0 THEN 'general' WHEN 1 THEN 'artist' WHEN 2 THEN 'character'
                WHEN 3 THEN 'copyright' ELSE 'meta' END)::{category_t},
    0
FROM generate_series(0, {tag_count - 1}) AS g(i);

-- 8 deterministic tags per media
INSERT INTO {p}media_tags (media_id, tag_id, implied)
SELECT m.id, ((m.id * 7 + k) % {tag_count}) + 1, false
FROM {p}media m, generate_series(0, {TAGS_PER_MEDIA - 1}) AS k
ON CONFLICT DO NOTHING;

-- one popular tag (tag_0007) on every fifth media
INSERT INTO {p}media_tags (media_id, tag_id, implied)
SELECT id, 8, false FROM {p}media WHERE id % 5 = 0
ON CONFLICT DO NOTHING;

UPDATE {p}tags t
SET post_count = (SELECT count(*) FROM {p}media_tags mt WHERE mt.tag_id = t.id);

ANALYZE {p}media;
ANALYZE {p}tags;
ANALYZE {p}media_tags;
COMMIT;
"""


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--style", choices=["py", "rs"], required=True)
    ap.add_argument("--media", type=int, default=MEDIA_COUNT)
    ap.add_argument("--tags", type=int, default=TAG_COUNT)
    args = ap.parse_args()
    # Storage-compatible Rust app uses the upstream blombooru_* schema.
    prefix = "blombooru"
    sys.stdout.write(build(prefix, ENUM_TYPES, args.media, args.tags))


if __name__ == "__main__":
    main()
