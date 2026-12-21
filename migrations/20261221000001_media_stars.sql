-- Shared star rating (Rust-only feature, like blombooru_password_reset_tokens):
-- one 0.5-5.0 rating per media row, set via PATCH /api/media/{id} {"stars": n}
-- (null/0 clears). Kept in its own table so the upstream blombooru_media
-- schema stays untouched and a rollback to the Python app is lossless.
CREATE TABLE IF NOT EXISTS blombooru_media_stars (
    media_id INTEGER PRIMARY KEY REFERENCES blombooru_media(id) ON DELETE CASCADE,
    stars DOUBLE PRECISION NOT NULL CHECK (stars >= 0.5 AND stars <= 5.0),
    updated_by VARCHAR(50),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
